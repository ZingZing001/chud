# chud's shell integration for zsh, step two: tells chud where each prompt, command and its
# output begin (OSC 133, as iTerm2, Ghostty and WezTerm read it), which folder the shell is in
# (OSC 7), and which Python environment is active. chud shows these above the terminal, so the
# prompt can stay small. Nothing here runs a program: each prompt costs well under a millisecond.
#
# It installs itself at the first prompt, after your .zshrc, so it goes around whatever your
# own setup put in place rather than under it.

builtin autoload -Uz add-zsh-hook

typeset -gi _chud_status=0 _chud_running=0
typeset -g _chud_cwd= _chud_env=

# The folder, as a file:// URL with anything unusual percent-encoded.
_chud_report_cwd() {
  [[ $PWD == "$_chud_cwd" ]] && return
  _chud_cwd=$PWD
  builtin emulate -L zsh
  local LC_ALL=C dir=$PWD out= ch hex
  local -i i
  for (( i = 1; i <= ${#dir}; i++ )); do
    ch=${dir[i]}
    if [[ $ch == [a-zA-Z0-9/._~-] ]]; then
      out+=$ch
    else
      builtin printf -v hex '%%%02X' "'$ch"
      out+=$hex
    fi
  done
  builtin print -n "\e]7;file://${HOST}${out}\a"
}

# The environments chud shows beside the folder: a Python virtualenv, a conda environment.
_chud_report_env() {
  local env="${VIRTUAL_ENV:t}|${CONDA_DEFAULT_ENV-}"
  [[ $env == "$_chud_env" ]] && return
  _chud_env=$env
  builtin print -n "\e]6973;venv=${VIRTUAL_ENV:t}\a\e]6973;conda=${CONDA_DEFAULT_ENV-}\a"
}

# First of all the prompt hooks, so it sees the command's own exit status.
_chud_save_status() {
  _chud_status=$?
}

# Last of them, so the prompt it marks is the one that is drawn.
_chud_precmd() {
  if (( _chud_running )); then
    builtin print -n "\e]133;D;${_chud_status}\a"
    _chud_running=0
  fi
  _chud_report_cwd
  _chud_report_env
  builtin print -n "\e]133;A\a"
  # where what you type begins; a prompt setup that rebuilds PS1 each time loses it, so it
  # goes back on every time
  [[ $PS1 == *$'\e]133;B\a'* ]] || PS1+=$'%{\e]133;B\a%}'
}

_chud_preexec() {
  _chud_running=1
  builtin print -n "\e]133;C\a"
}

# Runs once, at the first prompt: everything your .zshrc set up is in place by then.
_chud_install() {
  add-zsh-hook -d precmd _chud_install
  # first and last, around whatever else runs before a prompt
  precmd_functions=(_chud_save_status ${precmd_functions:#(_chud_save_status|_chud_precmd)} _chud_precmd)
  add-zsh-hook preexec _chud_preexec
  # nothing has run yet: whatever the startup files ended on is not a command's status
  _chud_status=0
  if [[ ${CHUD_KIT-} == 1 ]] && _chud_untouched; then
    builtin source "$CHUD_SHELL/kit.zsh"
    _chud_kit_precmd
  fi
  _chud_precmd
}

# A shell nobody has set up: the prompt is still zsh's own, or the one macOS puts in /etc/zshrc,
# and nothing else runs before each prompt. Prompt themes (Powerlevel10k, Starship, Pure, Oh My
# Zsh's) all hook in there, and some only set the prompt from that hook, after this looks.
_chud_untouched() {
  [[ $PS1 == '%m%# ' || $PS1 == '%n@%m %1~ %# ' ]] || return 1
  local -a others=(${precmd_functions:#_chud_*}) # an array: (( )) would join it into one word
  (( ! $#others && ! $+functions[precmd] ))
}

add-zsh-hook precmd _chud_install
