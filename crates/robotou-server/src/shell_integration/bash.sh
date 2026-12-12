# robotou Bash integration v1. Sourced by a private --rcfile after the user's .bashrc.
[[ $- == *i* ]] || return 0
[[ -n ${ROBOTOU_SHELL_TOKEN-} ]] || return 0
[[ -z ${__robotou_owner_pid-} ]] || return 0
(( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )) || {
    unset ROBOTOU_SHELL_TOKEN ROBOTOU_LOAD_BASH_COMPLETION
    return 0
}

# Bash 5.1's native PROMPT_COMMAND array is the composition boundary. Integration is declined
# before changing anything when errexit is already active or prompt controls cannot be restored.
__robotou_ps0_declaration=$(declare -p PS0 2>/dev/null || :)
__robotou_ps1_declaration=$(declare -p PS1 2>/dev/null || :)
__robotou_prompt_command_declaration=$(declare -p PROMPT_COMMAND 2>/dev/null || :)
if [[ $- == *e* ]] ||
   [[ $__robotou_ps0_declaration =~ ^declare\ -[^[:space:]]*r ]] ||
   [[ $__robotou_ps1_declaration =~ ^declare\ -[^[:space:]]*r ]] ||
   [[ $__robotou_prompt_command_declaration =~ ^declare\ -[^[:space:]]*r ]] ||
   [[ $__robotou_ps0_declaration =~ ^declare\ -[^[:space:]]*x ]] ||
   [[ $__robotou_ps1_declaration =~ ^declare\ -[^[:space:]]*x ]] ||
   [[ $__robotou_prompt_command_declaration =~ ^declare\ -[^[:space:]]*x ]] ||
   [[ -n $__robotou_ps0_declaration && $__robotou_ps0_declaration != 'declare -- PS0='* ]] ||
   [[ -n $__robotou_ps1_declaration && $__robotou_ps1_declaration != 'declare -- PS1='* ]] ||
   [[ -n $__robotou_prompt_command_declaration &&
      $__robotou_prompt_command_declaration != 'declare -- PROMPT_COMMAND='* &&
      $__robotou_prompt_command_declaration != 'declare -a PROMPT_COMMAND='* ]]
then
    unset __robotou_ps0_declaration __robotou_ps1_declaration
    unset __robotou_prompt_command_declaration ROBOTOU_SHELL_TOKEN ROBOTOU_LOAD_BASH_COMPLETION
    return 0
fi

__robotou_owner_pid=$$
__robotou_token=$ROBOTOU_SHELL_TOKEN
__robotou_load_completion=${ROBOTOU_LOAD_BASH_COMPLETION-1}
unset ROBOTOU_SHELL_TOKEN ROBOTOU_LOAD_BASH_COMPLETION
__robotou_epoch=0
__robotou_sequence=0
__robotou_seen_prompt=0
__robotou_binding_safe=0
__robotou_disabled=0

__robotou_emit() { printf '\e]777;robotou;1;%s\a' "$1" || :; return 0; }
__robotou_mark() { printf '\e]133;%s\a' "$1" || :; return 0; }
__robotou_field() {
    local value=${1-}
    value=${value//'%'/'%25'}
    value=${value//';'/'%3B'}
    printf %s "$value" || :
    return 0
}
__robotou_keymap() {
    local option= state= emacs=0 vi=0
    while read -r option state; do
        [[ $option == emacs && $state == on ]] && emacs=1
        [[ $option == vi && $state == on ]] && vi=1
    done < <(set -o)
    if (( emacs && !vi )); then printf emacs || :; elif (( vi )); then printf vi || :; else printf custom || :; fi
    return 0
}
__robotou_sensitive() {
    local line=${1-} lower
    lower=${line,,}
    [[ $line == [[:space:]]* ]] && return 0
    case " $lower " in
        *' sudo '*|*' su '*|*' doas '*|*password*|*passwd*|*token*|*secret*|*authorization*|*cookie*|*private-key*|*' read '*) return 0 ;;
    esac
    [[ $line == *[[:cntrl:]]* ]]
}
__robotou_exportable() {
    local LC_ALL=C value=${1-} limit=${2-0}
    (( ${#value} <= limit )) && [[ $value != *[[:cntrl:]]* ]]
}
__robotou_report() {
    (( ! __robotou_disabled )) && [[ $$ == "$__robotou_owner_pid" && ${READLINE_LINE+x} ]] || return 0
    local line=$READLINE_LINE cursor=${READLINE_POINT-0} privacy=eligible cwd=${PWD-} encoded_line encoded_cwd body prefix
    prefix=${line:0:cursor}
    local LC_ALL=C
    cursor=${#prefix}
    ((__robotou_sequence += 1))
    if ! __robotou_exportable "$line" 4096 || __robotou_sensitive "$line"; then
        line=
        cursor=0
        privacy=ineligible
    fi
    if ! __robotou_exportable "$cwd" 4096; then cwd=; fi
    encoded_line=$(__robotou_field "$line")
    encoded_cwd=$(__robotou_field "$cwd")
    body="report;$__robotou_token;$__robotou_epoch;$__robotou_sequence;$cursor;$privacy;$encoded_cwd;$encoded_line"
    if (( ${#body} + 18 > 16384 )); then
        cursor=0
        privacy=ineligible
        encoded_line=
        encoded_cwd=
        body="report;$__robotou_token;$__robotou_epoch;$__robotou_sequence;$cursor;$privacy;$encoded_cwd;$encoded_line"
    fi
    printf '\e]777;robotou;1;%s\a' "$body" > /dev/tty || :
    return 0
}
__robotou_restore_declaration() {
    local name=${1-} declaration=${2-}
    unset -v "$name" || :
    if [[ -n $declaration ]]; then
        declaration=${declaration/#declare -a /declare -ga }
        declaration=${declaration/#declare -- /declare -g -- }
        builtin eval "$declaration" || :
    fi
    return 0
}
__robotou_restore() {
    __robotou_restore_declaration PS0 "$__robotou_ps0_declaration"
    __robotou_restore_declaration PS1 "$__robotou_ps1_declaration"
    __robotou_restore_declaration PROMPT_COMMAND "$__robotou_prompt_command_declaration"
    return 0
}
__robotou_remove_owned_bindings() {
    local macros bind_x
    macros=$(bind -m emacs-standard -s 2>/dev/null || :) || :
    bind_x=$(bind -m emacs-standard -X 2>/dev/null || :) || :
    if __robotou_function_bound '\e[777~' redraw-current-line; then
        bind -m emacs-standard -r '\e[777~' 2>/dev/null || :
    fi
    if __robotou_report_binding_owned "$bind_x"; then
        bind -m emacs-standard -r '\e[778~' 2>/dev/null || :
    fi
    if __robotou_binding_line_exact "$macros" '\e[779~' '"\e[779~": "\e[777~"'; then
        bind -m emacs-standard -r '\e[779~' 2>/dev/null || :
    fi
    return 0
}
__robotou_disable() {
    local epoch=$__robotou_epoch
    if (( __robotou_disabled )); then return 0; fi
    __robotou_emit "phase;$__robotou_token;suspended;$epoch"
    __robotou_disabled=1
    __robotou_restore
    __robotou_remove_owned_bindings
    return 0
}
__robotou_prompt_capture() {
    __robotou_saved_status=$?
    if (( __robotou_disabled )); then return 0; fi
    if [[ $- == *e* ]]; then
        __robotou_disable
        return 0
    fi
    if (( __robotou_seen_prompt )); then __robotou_mark "D;$__robotou_saved_status"; fi
    __robotou_seen_prompt=1
    ((__robotou_epoch += 1)) || :
    __robotou_mark A
    __robotou_emit "phase;$__robotou_token;prompt;$__robotou_epoch"
    return 0
}
__robotou_function_bound() {
    local sequence=${1-} function=${2-} line
    while IFS= read -r line; do
        [[ $line == "$function can be found on "* && $line == *"\"$sequence\""* ]] && return 0
    done < <(bind -m emacs-standard -P 2>/dev/null || :)
    return 1
}
__robotou_private_vacant() {
    local sequence=${1-} line
    while IFS= read -r line; do [[ $line == *"\"$sequence\""* ]] && return 1; done < <(bind -m emacs-standard -P 2>/dev/null || :)
    while IFS= read -r line; do [[ $line == *"\"$sequence\""* ]] && return 1; done < <(bind -m emacs-standard -s 2>/dev/null || :)
    while IFS= read -r line; do [[ $line == *"\"$sequence\""* ]] && return 1; done < <(bind -m emacs-standard -X 2>/dev/null || :)
    return 0
}
__robotou_editing_policy_safe() {
    __robotou_function_bound '\C-a' beginning-of-line &&
    __robotou_function_bound '\C-b' backward-char &&
    __robotou_function_bound '\C-d' delete-char &&
    __robotou_function_bound '\C-e' end-of-line &&
    __robotou_function_bound '\C-f' forward-char &&
    __robotou_function_bound '\C-h' backward-delete-char &&
    __robotou_function_bound '\C-i' complete &&
    __robotou_function_bound '\C-j' accept-line &&
    __robotou_function_bound '\C-m' accept-line &&
    __robotou_function_bound '\C-?' backward-delete-char &&
    __robotou_function_bound '\e[D' backward-char &&
    __robotou_function_bound '\e[C' forward-char &&
    __robotou_function_bound '\e[H' beginning-of-line &&
    __robotou_function_bound '\e[F' end-of-line
}
# True when exactly one listed line names the sequence and that line is one of the expected forms.
__robotou_binding_line_exact() {
    local text=${1-} sequence=${2-} line expected matched found=0
    shift 2
    while IFS= read -r line; do
        if [[ $line == *"\"$sequence\""* ]]; then
            matched=0
            for expected in "$@"; do
                if [[ $line == "$expected" ]]; then
                    matched=1
                    break
                fi
            done
            (( matched )) || return 1
            ((found += 1))
        fi
    done <<< "$text"
    (( found == 1 ))
}
# `bind -X` prints `"seq": "command"` up to Bash 5.2 and `"seq" "command"` from 5.3.
__robotou_report_binding_owned() {
    __robotou_binding_line_exact "${1-}" '\e[778~' \
        '"\e[778~": "__robotou_report"' '"\e[778~" "__robotou_report"'
}
__robotou_private_installed() {
    local functions macros bind_x
    functions=$(bind -m emacs-standard -P 2>/dev/null || :)
    macros=$(bind -m emacs-standard -s 2>/dev/null || :)
    bind_x=$(bind -m emacs-standard -X 2>/dev/null || :)
    __robotou_binding_line_exact "$functions" '\e[777~' 'redraw-current-line can be found on "\e[777~".' &&
    __robotou_report_binding_owned "$bind_x" &&
    __robotou_binding_line_exact "$macros" '\e[779~' '"\e[779~": "\e[777~"'
}
__robotou_prompt_ready() {
    __robotou_saved_status=$?
    (( ! __robotou_disabled )) && [[ $$ == "$__robotou_owner_pid" ]] || return 0
    if [[ $- == *e* ]]; then
        __robotou_disable
        return 0
    fi
    if [[ ${PS0-} != *'\[\e]133;C\a\]' || ${PS1-} != *'\[\e]133;B\a\]' ]]; then
        __robotou_emit "phase;$__robotou_token;suspended;$__robotou_epoch"
        return 0
    fi
    local keymap
    keymap=$(__robotou_keymap) || keymap=custom
    if (( ! __robotou_binding_safe )) || ! __robotou_editing_policy_safe || ! __robotou_private_installed; then
        keymap=custom
    fi
    __robotou_emit "phase;$__robotou_token;editable;$__robotou_epoch"
    __robotou_emit "ready;$__robotou_token;$__robotou_epoch;$keymap"
    return 0
}

if __robotou_editing_policy_safe &&
   __robotou_private_vacant '\e[777~' &&
   __robotou_private_vacant '\e[778~' &&
   __robotou_private_vacant '\e[779~' &&
   bind -m emacs-standard '"\e[777~": redraw-current-line' &&
   bind -m emacs-standard -x '"\e[778~":__robotou_report' &&
   bind -m emacs-standard '"\e[779~":"\e[777~"'
then
    __robotou_binding_safe=1
fi

# Bash restores the command status independently for every native array element. Robotou's
# elements always succeed; user array elements remain separate, and a scalar remains one element.
__robotou_user_prompt_commands=()
if [[ $__robotou_prompt_command_declaration == 'declare -a '* ]]; then
    __robotou_user_prompt_commands=("${PROMPT_COMMAND[@]}")
elif [[ -n ${PROMPT_COMMAND-} ]]; then
    __robotou_user_prompt_commands=("$PROMPT_COMMAND")
fi
PROMPT_COMMAND=(__robotou_prompt_capture)
PROMPT_COMMAND+=("${__robotou_user_prompt_commands[@]}")
PROMPT_COMMAND+=(__robotou_prompt_ready)
unset __robotou_user_prompt_commands

# Only fixed, nonprinting prompt escapes are added. No robotou command or parameter expansion is
# ever evaluated while Bash expands PS0/PS1, even when a user hook toggles promptvars.
PS0="${PS0-}"'\[\e]133;C\a\]'
PS1="${PS1-}"'\[\e]133;B\a\]'

__robotou_emit "hello;$__robotou_token;bash;$(__robotou_field "$BASH_VERSION");unix"

if [[ $__robotou_load_completion == 1 && -z ${BASH_COMPLETION_VERSINFO+x} && -z ${_BASH_COMPLETION_VERSINFO+x} ]]; then
    for __robotou_completion in \
        /usr/share/bash-completion/bash_completion \
        /etc/bash_completion \
        /usr/local/share/bash-completion/bash_completion
    do
        if [[ -r $__robotou_completion ]]; then
            . "$__robotou_completion"
            break
        fi
    done
    unset __robotou_completion
fi
unset __robotou_load_completion
