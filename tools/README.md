# tools

Checks that run a real chud in a pty. Each makes a throwaway HOME with stand-in `claude` and
`copilot` programs, so nothing here touches your saved sessions, your chats or your quota.
Build first (`cargo build --release`); every script takes another binary to compare against.

- `python3 tools/restore.py` — sessions come back after chud is killed: a chat opened by typing
  `claude --resume`, twice over; a second chud leaving the first one's alone; a chat saved twice
  resumed once; an agent you quit staying quit. Exits non-zero on a failure.
- `python3 tools/selection.py` — a selection held past a pane's edge keeps scrolling and copies
  everything it passed over, in order: in a full-screen program that scrolls itself (the
  stand-in `fullscreen.py`, built like Claude Code's and Copilot's screens), both ways, and in a
  plain shell. Puts your clipboard back afterwards.
- `python3 tools/shell.py` — shell integration with a real zsh: the header shows the folder,
  the branch and a failure; a restart reopens the shell where it moved to; a long command's end
  is a notification when you are elsewhere, and an agent run inside the shell is not.
- `python3 tools/review.py` — the turn review with a stand-in agent that commits part of its work:
  the header, sidebar and notification say what the turn changed, the review lists the committed
  file, and Enter or a click on a changed row opens the editor at that line.
- `python3 tools/load.py [chud] [seconds]` — chud's CPU with twelve sessions printing hard.
  Run it on the build before and after a change to the drawing or the event loop.
- `python3 tools/shot.py out.png [--light] [--size 110x42] [actions]` — a PNG of what chud draws,
  for looking at a UI change. `m:22,0` clicks the Dashboard button, `k:\x01?` opens help.
  Needs `pip install pyte pillow fonttools`.
