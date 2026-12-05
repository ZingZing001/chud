#!/usr/bin/env python3
"""Checks the turn review end to end: an agent's turn shows what it changed (including work it
committed itself and a file it created), the Done notification says so, the review lists it,
and Enter or a click on a changed row opens the editor at that line. Usage: tools/review.py [chud binary]."""
import json, os, re, subprocess, sys
from harness import Chud, Home, REPO, Screen

binary = sys.argv[1] if len(sys.argv) > 1 else REPO + "/target/release/chud"
failed = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f"\n     {detail}" if not ok else ""))
    if not ok:
        failed.append(name)


# A stand-in Claude: Enter starts a turn that edits a.txt and commits it, edits b.txt, creates
# c.txt, then stops; the next turn edits a.txt once more. It reports like the warp plugin does.
AGENT = r'''#!/usr/bin/env python3
import os, subprocess, sys, time
osc = lambda e: (sys.stdout.write('\x1b]777;notify;warp://cli-agent;{"event":"%s"}\x07' % e), sys.stdout.flush())
git = lambda *a: subprocess.run(["git", "-c", "user.email=t@t", "-c", "user.name=t", *a], check=True, capture_output=True)
print("stand-in agent: Enter starts a turn, q quits in the middle of one", flush=True)
for line in sys.stdin:
    # turns are counted across runs of the agent, in a file beside it
    turn = int(open("../turns").read()) + 1 if os.path.exists("../turns") else 1
    open("../turns", "w").write(str(turn))
    osc("prompt_submit")
    if line.strip() == "q":
        time.sleep(0.8)
        open("d.txt", "w").write("one\ntwo\n")
        sys.exit(0)  # gone mid-turn: no stop
    time.sleep(0.8)
    if turn == 1:
        lines = open("a.txt").read().splitlines()
        lines[4] = "LINE 5, changed and committed by the agent"
        open("a.txt", "w").write("\n".join(lines) + "\n")
        git("commit", "-qam", "the agent commits its own work")
        open("b.txt", "a").write("added to b\n")
        open("c.txt", "w").write("a new file\n")
    else:
        open("a.txt", "a").write("line 11\n")
    osc("stop")
    print(f"turn {turn} done", flush=True)
'''

home = Home()
proj = home.dir + "/proj"
os.makedirs(proj)
open(f"{proj}/a.txt", "w").write("".join(f"line {i}\n" for i in range(1, 11)))
open(f"{proj}/b.txt", "w").write("b\n")
subprocess.run("git init -q -b main && git add -A && git -c user.email=t@t -c user.name=t commit -qm base", shell=True, cwd=proj, check=True)
# a native `claude`, as the real one is, running the stand-in as its child: chud knows the agent
# in front by the program that leads the terminal's foreground
open(f"{home.dir}/agent.py", "w").write(AGENT)
open(f"{home.dir}/agent.c", "w").write('#include <stdlib.h>\nint main(void) { return system("exec python3 %s/agent.py"); }\n' % home.dir)
subprocess.run(["cc", "-w", "-o", f"{home.bin}/claude", f"{home.dir}/agent.c"], check=True)
opened = home.dir + "/opened.log"
cfg = {"theme": "dark", "editor": "echo {root} {file}:{line} >> " + opened}
open(f"{home.dir}/.config/chud/config.json", "w").write(json.dumps(cfg))
home.state({"side": 34, "groups": [{"id": 0, "name": "all", "collapsed": False}],
            "sessions": [{"argv": ["claude"], "cwd": proj, "group": 0, "sid": "", "worked": 0, "resume": None}], "layout": 0})

out, scr = bytearray(), Screen(150, 40)
c = Chud(binary, home, cols=150, rows=40, feed=lambda d: (out.extend(d), scr.feed(d)), TERM_PROGRAM="WezTerm")
text = lambda since=0: re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", out[since:].decode(errors="replace"))
# what the editor was asked to open: the repository as a project, and the file at a line
log = lambda: open(opened).read().splitlines() if os.path.exists(opened) else []
c.pump(3)

os.write(c.fd, b"\x1b[O")  # the window loses focus, so the end of the turn is news
c.pump(0.3)
mark = len(out)
c.type("\r", 4)
now = text(mark)
# a.txt's line 5 changed, a line added to b.txt, c.txt new
check("the header and sidebar say what the turn changed", now.count("+3 −1") >= 2 and "+3 −1 · 3 files" in now, now[-500:])
note = re.findall(r"\]777;notify;([^\x07]*)\x07", out[mark:].decode(errors="replace"))
check("the Done notification says it too", any("3 files" in n for n in note), note)

os.write(c.fd, b"\x1b[I")  # back
c.pump(0.3)
mark = len(out)
os.write(c.fd, b"\x01d")  # C-a d: the review of the session's last turn
c.pump(1.5)
now = text(mark)
check("the review lists the file the agent committed itself", "a.txt" in now and "b.txt" in now and "c.txt" in now, now[-800:])
check("as a turn of its own, in the session's own pane under its header", "turn 1 of 1" in scr.text() and "claude" in scr.text().split("\n")[1], scr.text()[:600])
check("with a button for the editor", re.search(r"Open in\s+echo", scr.text()) is not None, scr.text()[:400])

c.type("\r", 1)
check("Enter opens the repository with the first change at its line", log()[-1:] == [f"{proj} {proj}/a.txt:5"], log())

# a click on a changed row. The review is in the session's own pane: below the toolbar, the
# session's two-row header and the review's buttons (y=4), right of the sidebar and the file
# list. a.txt's hunk header is the 5th row, then 3 lines of context, removed line 5, added line 5
side, cols, top = 34, 150, 1 + 2 + 1
body_x = side + min((cols - side) // 3, 44)
for row, want in ((4, 2), (9, 5)):
    os.write(c.fd, f"\x1b[<0;{body_x + 5};{top + row + 1}M\x1b[<0;{body_x + 5};{top + row + 1}m".encode())
    c.pump(0.8)
    check(f"a click on row {row} opens line {want}", log()[-1:] == [f"{proj} {proj}/a.txt:{want}"], log())

# a second turn: the review moves between them, and neither shows the other's changes
os.write(c.fd, b"\x1b")  # Esc closes the review
c.pump(0.5)
c.type("\r", 4)
mark = len(out)
os.write(c.fd, b"\x01d")
c.pump(1.5)
now = text(mark)
check("the next turn is reviewed on its own", "turn 2 of 2" in scr.text() and "+1 −0 · 1 file" in scr.text(), scr.text()[:600])
mark = len(out)
c.type("[", 1)
# only what differs is redrawn: the first turn's other files reappear in the list
check("and [ goes back to the turn before", "c.txt" in text(mark) and "b.txt" in text(mark), text(mark)[-300:])
c.kill()

# The agent as people usually run it: typed into a shell, or a restored chat in one. Quitting it
# in the middle of a turn ends that turn, and the next run's turns are counted again.
home2 = Home()
proj = home2.dir + "/proj"
os.makedirs(proj)
open(f"{proj}/a.txt", "w").write("".join(f"line {i}\n" for i in range(1, 11)))
subprocess.run("git init -q -b main && git add -A && git -c user.email=t@t -c user.name=t commit -qm base", shell=True, cwd=proj, check=True)
open(f"{home2.dir}/agent.py", "w").write(AGENT)
open(f"{home2.dir}/turns", "w").write("1")  # straight to the later turns' edits
open(f"{home2.dir}/agent.c", "w").write('#include <stdlib.h>\nint main(void) { return system("exec python3 %s/agent.py"); }\n' % home2.dir)
subprocess.run(["cc", "-w", "-o", f"{home2.bin}/claude", f"{home2.dir}/agent.c"], check=True)
open(f"{home2.dir}/.config/chud/config.json", "w").write(json.dumps(cfg))
# the shell starts outside any repository, and the agent is started in one on the same line,
# so the shell never gets to report the folder it moved to before the agent is working
home2.state({"side": 34, "groups": [{"id": 0, "name": "all", "collapsed": False}],
             "sessions": [{"argv": ["zsh"], "cwd": home2.dir, "group": 0, "sid": "", "worked": 0, "resume": None}], "layout": 0})
out, scr = bytearray(), Screen(150, 40)
c = Chud(binary, home2, cols=150, rows=40, feed=lambda d: (out.extend(d), scr.feed(d)))
c.pump(3)
c.type("cd proj && claude\r", 2.5)
mark = len(out)
c.type("\r", 4)
check("in a shell: the turn is counted", "+1 −0 · 1 file" in text(mark), text(mark)[-400:])
c.type("q\r", 3)  # the agent quits in the middle of a turn, back to the shell
c.type("claude\r", 2.5)
c.type("\r", 4)
mark = len(out)
os.write(c.fd, b"\x01d")
c.pump(1.5)
now = text(mark)
# the review's title is drawn whole (the header's count only redraws the digit that changed)
check("after quitting mid-turn, the next turn is counted on its own", "turn 3 of 3" in scr.text() and "+1 −0 · 1 file" in scr.text(), scr.text()[:600])
mark = len(out)
c.type("[", 1)
check("and the turn cut short was kept as one of its own, with what it did before it quit", "d.txt" in text(mark), text(mark)[-300:])
c.kill()

print("\n" + ("all passed" if not failed else f"{len(failed)} failed: {', '.join(failed)}"))
sys.exit(1 if failed else 0)
