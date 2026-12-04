#!/usr/bin/env python3
"""Checks chud's shell integration end to end with a real zsh: the header shows the folder, the
repository and how the last command went; a restart reopens the shell where it was; a long
command's end is news, an agent's run inside the shell is not. Usage: tools/shell.py [chud binary]."""
import json, os, re, sys, time
from harness import Chud, Home, REPO

binary = sys.argv[1] if len(sys.argv) > 1 else REPO + "/target/release/chud"
failed = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f"\n     {detail}" if not ok else ""))
    if not ok:
        failed.append(name)


home = Home()
open(f"{home.dir}/.config/chud/config.json", "w").write(json.dumps({"theme": "dark", "notify_after": 2}))
out = bytearray()
# notifications come out as OSC 777 in the pty instead of on the desktop
c = Chud(binary, home, feed=out.extend, TERM_PROGRAM="WezTerm")
c.pump(3)
text = lambda since=0: re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", out[since:].decode(errors="replace"))

c.type("mkdir proj && cd proj && git init -q -b main && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m x && touch new\r", 3)
now = text()
check("the header shows the folder the shell moved to", "~/proj" in now, now[-600:])
check("and its branch, with the untracked file", re.search(r"main\s*\?1", now) is not None)
saved = home.state()["sessions"][0]
check("a restart would reopen it there", saved["cwd"] == home.dir + "/proj", saved["cwd"])

c.type("false\r", 1.5)
check("a failure shows with its exit status", "✕ exit 1" in text(), text()[-400:])

os.write(c.fd, b"\x1b[O")  # the window loses focus: in one write, or it reads as Escape
c.pump(0.3)
mark = len(out)
c.type("sleep 3\r", 4.5)
after = text(mark)
check("a long command shows as running", "running" in after)
note = re.findall(r"\]777;notify;([^\x07]*)\x07", out[mark:].decode(errors="replace"))
check("its end is a notification when you are elsewhere", any("finished in 3s" in n for n in note), note)

mark = len(out)
c.type("claude\r", 4)  # the stand-in agent, which sits until interrupted
c.type("\x03", 2)
note = re.findall(r"\]777;notify;([^\x07]*)\x07", out[mark:].decode(errors="replace"))
check("an agent run inside the shell is not the shell's news", not any("exit" in n or "ended" in n or "finished" in n for n in note), note)
c.kill()

# the kit is for a shell nobody has set up; a theme that sets its prompt only from its own hook
# before each prompt, as Powerlevel10k does, has to be noticed all the same
for name, zshrc, kit in (("nobody's", "", "1"), ("a theme's", "_theme() { PS1='theme> ' }\nautoload -Uz add-zsh-hook\nadd-zsh-hook precmd _theme\n", "0")):
    home = Home()
    open(f"{home.dir}/.zshrc", "w").write(zshrc)
    out = bytearray()
    c = Chud(binary, home, feed=out.extend)
    c.pump(3)
    c.type("echo kit=$+functions[_zsh_autosuggest_start]\r", 1.5)
    check(f"the kit {'loads in' if kit == '1' else 'stays out of'} {name} shell", f"kit={kit}" in text(), text()[-300:])
    c.kill()

print("\n" + ("all passed" if not failed else f"{len(failed)} failed: {', '.join(failed)}"))
sys.exit(1 if failed else 0)
