# chud's shell integration for zsh, step one. chud starts zsh with ZDOTDIR pointing at this
# folder, so zsh reads this file first. It puts your own ZDOTDIR back and reads your .zshenv,
# so zsh goes on to read your .zprofile, .zshrc and .zlogin exactly as it always does. Nothing
# of yours is edited.
if [[ -n "${CHUD_ZDOTDIR-}" ]]; then
  ZDOTDIR=$CHUD_ZDOTDIR
else
  builtin unset ZDOTDIR
fi
builtin unset CHUD_ZDOTDIR

if [[ -f "${ZDOTDIR:-$HOME}/.zshenv" ]]; then
  builtin source "${ZDOTDIR:-$HOME}/.zshenv"
fi

# the rest is for a shell you type into
if [[ -o interactive && -n "${CHUD_SHELL-}" && -f "$CHUD_SHELL/chud.zsh" ]]; then
  builtin source "$CHUD_SHELL/chud.zsh"
fi
