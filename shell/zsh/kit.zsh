# chud's zsh kit: what most people install Oh My Zsh and Powerlevel10k for, for a shell nobody
# has set up yet. chud only loads it when your prompt is still zsh's default, and
# `"zsh_kit": false` in ~/.config/chud/config.json turns it off.
#
# Suggestions as you type (zsh-autosuggestions) and colours for what you type
# (zsh-syntax-highlighting) are the original plugins, bundled; the rest is zsh's own.

# History: long, shared between sessions as you go, without repeats or lines you start with a space.
(( HISTSIZE < 50000 )) && HISTSIZE=50000
(( SAVEHIST < 50000 )) && SAVEHIST=50000
: ${HISTFILE:=${ZDOTDIR:-$HOME}/.zsh_history}
setopt share_history hist_ignore_all_dups hist_ignore_space hist_reduce_blanks extended_history
setopt interactive_comments no_beep

# Completion: a menu you move through, matching regardless of case.
if (( ! $+functions[compdef] )); then
  builtin autoload -Uz compinit
  _chud_cache=${XDG_CACHE_HOME:-$HOME/.cache}
  [[ -d $_chud_cache ]] || command mkdir -p $_chud_cache
  compinit -C -d "$_chud_cache/chud-zcompdump-$ZSH_VERSION"
fi
zstyle ':completion:*' menu select
zstyle ':completion:*' matcher-list 'm:{a-zA-Z}={A-Za-z}' 'r:|=*' 'l:|=* r:|=*'
zstyle ':completion:*' list-colors ${(s.:.)LS_COLORS}

# Up and down search history for lines starting with what you have typed.
builtin autoload -Uz up-line-or-beginning-search down-line-or-beginning-search
zle -N up-line-or-beginning-search
zle -N down-line-or-beginning-search
for key in '^[[A' '^[OA'; do bindkey $key up-line-or-beginning-search; done
for key in '^[[B' '^[OB'; do bindkey $key down-line-or-beginning-search; done

# The prompt: the folder, and ❯ in red when the last command failed. Branch, environment and how
# long things took are in chud's header above the terminal, worked out off the shell's time.
# After you press Enter it shrinks to ❯ alone, so the scrollback reads as commands and output.
# Coloured from the status chud.zsh recorded, not %?, which at the first prompt is whatever the
# startup files ended on (macOS's /etc/zshrc ends on a test that usually fails).
_chud_kit_precmd() {
  local mark='%F{magenta}❯%f '
  (( _chud_status )) && mark='%F{red}❯%f '
  _chud_prompt_done=$mark
  PS1="%B%(4~|…/%3~|%~)%b $mark"
}
precmd_functions=(_chud_save_status _chud_kit_precmd ${precmd_functions:#(_chud_save_status|_chud_kit_precmd)})
_chud_transient() {
  PS1=$_chud_prompt_done
  zle .reset-prompt
}
builtin autoload -Uz add-zle-hook-widget
add-zle-hook-widget zle-line-finish _chud_transient

# Suggestions from history, then completion, accepted with → or End; unless you have them already.
if (( ! $+functions[_zsh_autosuggest_start] )); then
  ZSH_AUTOSUGGEST_STRATEGY=(history completion)
  builtin source "$CHUD_SHELL/vendor/zsh-autosuggestions/zsh-autosuggestions.zsh"
  _zsh_autosuggest_start
fi

# Colours for commands, strings and mistakes as you type; last, as it has to be.
if (( ! $+functions[_zsh_highlight] )); then
  builtin source "$CHUD_SHELL/vendor/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh"
fi
