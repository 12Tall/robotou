# robotou Bash integration v1. Sourced by a private --rcfile after the user's .bashrc.
[[ $- == *i* ]] || return 0
[[ -n ${ROBOTOU_SHELL_TOKEN-} ]] || return 0
[[ -z ${__robotou_owner_pid-} ]] || return 0
(( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )) || {
    unset ROBOTOU_SHELL_TOKEN ROBOTOU_LOAD_BASH_COMPLETION ROBOTOU_HISTORY_EXCLUDE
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
    unset ROBOTOU_HISTORY_EXCLUDE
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
__robotou_last_report_epoch=0
__robotou_last_report_sequence=0
__robotou_last_exported_line=
__robotou_history_watermark=${HISTCMD-0}
unset ROBOTOU_HISTORY_EXCLUDE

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
    __robotou_last_report_epoch=$__robotou_epoch
    __robotou_last_report_sequence=$__robotou_sequence
    __robotou_history_watermark=${HISTCMD-0}
    if ! __robotou_exportable "$line" 4096; then
        line=
        cursor=0
        privacy=ineligible
    fi
    if [[ $privacy == eligible ]]; then
        __robotou_last_exported_line=$line
    else
        __robotou_last_exported_line=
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
    if __robotou_binding_line_exact "$macros" '\e[779~' '"\e[779~": "\e[777~\e[778~"'; then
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
    if (( __robotou_seen_prompt )); then
        __robotou_mark "D;$__robotou_saved_status"
    fi
    __robotou_ack_pending=0
    if (( __robotou_seen_prompt && __robotou_last_report_epoch == __robotou_epoch && __robotou_last_report_sequence > 0 )); then
        __robotou_ack_pending=1
    fi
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
__robotou_no_command_prefix() {
    local text=${1-} sequence=${2-} line
    while IFS= read -r line; do
        [[ $line == "\"$sequence"* ]] && return 1
    done <<< "$text"
    return 0
}
__robotou_decode_key() {
    local LC_ALL=C source=${1-} out= c next code hex i=0
    while (( i < ${#source} )); do
        c=${source:i:1}
        if [[ $c != \\ ]]; then
            printf -v code '%d' "'$c"
            ((i += 1))
        else
            ((i += 1)); (( i < ${#source} )) || return 1
            next=${source:i:1}; ((i += 1))
            case $next in
                C) [[ ${source:i:1} == - ]] || return 1; ((i += 1)); (( i < ${#source} )) || return 1
                   c=${source:i:1}; ((i += 1));
                   if [[ $c == '?' ]]; then code=127; else printf -v code '%d' "'$c"; ((code &= 31)); fi ;;
                e|E) code=27 ;;
                n) code=10 ;; r) code=13 ;; t) code=9 ;; b) code=8 ;;
                x) c=${source:i:2}; [[ $c =~ ^[0-9A-Fa-f]{2}$ ]] || return 1; code=$((16#$c)); ((i += 2)) ;;
                [0-7]) c=$next; while (( ${#c} < 3 && i < ${#source} )) && [[ ${source:i:1} == [0-7] ]]; do c+=${source:i:1}; ((i += 1)); done; code=$((8#$c)) ;;
                *) printf -v code '%d' "'$next" ;;
            esac
        fi
        printf -v hex '%02x' "$code"
        out+=$hex
    done
    REPLY=$out
}
__robotou_binding_key() {
    local line=${1-} encoded value
    [[ $line =~ ^\"(.*)\":\ (.*)$ ]] || [[ $line =~ ^\"(.*)\"\ (.*)$ ]] || return 1
    encoded=${BASH_REMATCH[1]}
    value=${BASH_REMATCH[2]}
    __robotou_decode_key "$encoded" || return 1
    REPLY_VALUE=$value
}
__robotou_binding_irrelevant() {
    local line=${1-}
    [[ -z $line || $line == '# '*' (not bound)' ]]
}
__robotou_exact_function() {
    local text=${1-} expected_key=${2-} expected_function=${3-} line found=0
    while IFS= read -r line; do
        __robotou_binding_key "$line" || continue
        if [[ $REPLY == "$expected_key" ]]; then
            [[ $REPLY_VALUE == "$expected_function" ]] || return 1
            ((found += 1))
        fi
    done <<< "$text"
    (( found == 1 ))
}
__robotou_no_foreign_prefix() {
    local text=${1-} safe=${2-} allow=${3-} line
    while IFS= read -r line; do
        __robotou_binding_key "$line" || continue
        [[ -n $allow && $REPLY == "$allow" ]] && continue
        [[ $REPLY == "$safe"* ]] && return 1
    done <<< "$text"
    return 0
}
__robotou_editing_policy_safe() {
    local dump=${1-} functions macros bind_x printable char sequence line key value
    local -A function_map=() macro_map=() bind_x_map=()
    dump=${dump#*$'\n__ROBOTOU_FUNCTIONS__'}
    functions=${dump%%$'\n__ROBOTOU_MACROS__'*}
    macros=${dump#*$'\n__ROBOTOU_MACROS__'}
    macros=${macros%%$'\n__ROBOTOU_BIND_X__'*}
    bind_x=${dump#*$'\n__ROBOTOU_BIND_X__'}
    bind_x=${bind_x%%$'\n__ROBOTOU_OPTIONS__'*}
    while IFS= read -r line; do
        __robotou_binding_irrelevant "$line" && continue
        __robotou_binding_key "$line" || return 1
        function_map["$REPLY"]=$REPLY_VALUE
    done <<< "$functions"
    while IFS= read -r line; do
        __robotou_binding_irrelevant "$line" && continue
        __robotou_binding_key "$line" || return 1
        macro_map["$REPLY"]=$REPLY_VALUE
    done <<< "$macros"
    while IFS= read -r line; do
        __robotou_binding_irrelevant "$line" && continue
        __robotou_binding_key "$line" || return 1
        bind_x_map["$REPLY"]=$REPLY_VALUE
    done <<< "$bind_x"
    [[ ${function_map[01]-} == beginning-of-line ]] || return 1
    [[ ${function_map[02]-} == backward-char ]] || return 1
    [[ ${function_map[05]-} == end-of-line ]] || return 1
    [[ ${function_map[06]-} == forward-char ]] || return 1
    [[ ${function_map[08]-} == backward-delete-char ]] || return 1
    [[ ${function_map[7f]-} == backward-delete-char ]] || return 1
    [[ ${function_map[1b5b337e]-} == delete-char ]] || return 1
    [[ ${function_map[1b5b44]-} == backward-char ]] || return 1
    [[ ${function_map[1b5b43]-} == forward-char ]] || return 1
    [[ ${function_map[1b5b48]-} == beginning-of-line ]] || return 1
    [[ ${function_map[1b5b46]-} == end-of-line ]] || return 1
    [[ ${function_map[0a]-} == accept-line ]] || return 1
    [[ ${function_map[0d]-} == accept-line ]] || return 1
    [[ ${function_map[0f]-} == operate-and-get-next ]] || return 1
    [[ ${function_map[1805]-} == edit-and-execute-command ]] || return 1
    for key in "${!function_map[@]}"; do
        value=${function_map[$key]}
        case $value in
            accept-line) [[ $key == 0a || $key == 0d ]] || return 1 ;;
            operate-and-get-next) [[ $key == 0f ]] || return 1 ;;
            edit-and-execute-command) [[ $key == 1805 ]] || return 1 ;;
        esac
    done
    printable=' !"#$%&'"'"'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\]^_`abcdefghijklmnopqrstuvwxyz{|}~'
    local i
    for ((i = 0; i < ${#printable}; i++)); do
        char=${printable:i:1}
        if [[ $char == \\ ]]; then REPLY=5c; else __robotou_decode_key "$char" || return 1; fi
        [[ ${function_map[$REPLY]-} == self-insert ]] || return 1
    done
    for key in "${!macro_map[@]}"; do
        [[ $key == 1b5b3737397e && ${macro_map[$key]} == '"\e[777~\e[778~"' ]] || return 1
    done
    for sequence in 01 02 05 06 08 7f 1b5b337e 1b5b44 1b5b43 1b5b48 1b5b46 0a 0d 0f 18; do
        for key in "${!bind_x_map[@]}"; do
            [[ $key == 1b5b3737387e ]] && continue
            [[ $key == "$sequence"* ]] && return 1
        done
    done
    for key in "${!bind_x_map[@]}"; do
        [[ $key == 1b5b3737387e ]] || return 1
        [[ ${bind_x_map[$key]} == '"__robotou_report"' || ${bind_x_map[$key]} == __robotou_report ]] || return 1
    done
    return 0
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
    local dump=${1-} functions macros bind_x
    dump=${dump#*$'\n__ROBOTOU_FUNCTIONS__'}
    functions=${dump%%$'\n__ROBOTOU_MACROS__'*}
    macros=${dump#*$'\n__ROBOTOU_MACROS__'}
    macros=${macros%%$'\n__ROBOTOU_BIND_X__'*}
    bind_x=${dump#*$'\n__ROBOTOU_BIND_X__'}
    __robotou_binding_line_exact "$functions" '\e[777~' '"\e[777~": redraw-current-line' &&
    __robotou_report_binding_owned "$bind_x" &&
    __robotou_binding_line_exact "$macros" '\e[779~' '"\e[779~": "\e[777~\e[778~"'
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
    local keymap=custom bindings history_line options readline_options safe=0 queued=0 decision=skipped current=${HISTCMD-0} newest=
    if read -r -t 0 <&0; then queued=1; fi
    bindings=$(unset HISTTIMEFORMAT; builtin history 1 2>/dev/null || :; printf '\n__ROBOTOU_SHELLOPTS__\n'; set -o; printf '\n__ROBOTOU_FUNCTIONS__\n'; bind -m emacs-standard -p 2>/dev/null; printf '\n__ROBOTOU_MACROS__\n'; bind -m emacs-standard -s 2>/dev/null; printf '\n__ROBOTOU_BIND_X__\n'; bind -m emacs-standard -X 2>/dev/null; printf '\n__ROBOTOU_OPTIONS__\n'; bind -m emacs-standard -v 2>/dev/null) || bindings=
    history_line=${bindings%%$'\n__ROBOTOU_SHELLOPTS__'*}
    history_line=${history_line%$'\n'}
    options=${bindings#*$'\n__ROBOTOU_SHELLOPTS__'}
    options=${options%%$'\n__ROBOTOU_FUNCTIONS__'*}
    readline_options=${bindings#*$'\n__ROBOTOU_OPTIONS__'}
    if (( __robotou_ack_pending && current == __robotou_history_watermark + 1 )) && [[ -n $__robotou_last_exported_line ]]; then
        if [[ $history_line =~ ^\ *([0-9]+)[\ *]\ (.*)$ ]] && (( BASH_REMATCH[1] == current - 1 )); then
            newest=${BASH_REMATCH[2]}
            [[ $newest == "$__robotou_last_exported_line" ]] && decision=added
        fi
    fi
    if (( __robotou_ack_pending )); then
        __robotou_emit "history;$__robotou_token;$__robotou_last_report_epoch;$__robotou_last_report_sequence;$decision"
    fi
    __robotou_last_exported_line=
    local option state emacs=0 vi=0
    while read -r option state; do
        [[ $option == emacs && $state == on ]] && emacs=1
        [[ $option == vi && $state == on ]] && vi=1
    done <<< "$options"
    if (( emacs && !vi )); then keymap=emacs; elif (( vi )); then keymap=vi; fi
    if (( __robotou_binding_safe )) && __robotou_editing_policy_safe "$bindings" && __robotou_private_installed "$bindings" && [[ $keymap == emacs ]] && [[ $readline_options == *'set convert-meta off'* ]]; then
        safe=1
    elif [[ $keymap == emacs ]]; then
        keymap=custom
    fi
    __robotou_emit "phase;$__robotou_token;editable;$__robotou_epoch"
    __robotou_emit "ready;$__robotou_token;$__robotou_epoch;$keymap;$safe;$queued"
    return 0
}

__robotou_initial_bindings=$(printf '\n__ROBOTOU_FUNCTIONS__\n'; bind -m emacs-standard -p 2>/dev/null; printf '\n__ROBOTOU_MACROS__\n'; bind -m emacs-standard -s 2>/dev/null; printf '\n__ROBOTOU_BIND_X__\n'; bind -m emacs-standard -X 2>/dev/null) || __robotou_initial_bindings=
if __robotou_editing_policy_safe "$__robotou_initial_bindings" &&
   __robotou_private_vacant '\e[777~' &&
   __robotou_private_vacant '\e[778~' &&
   __robotou_private_vacant '\e[779~' &&
   bind -m emacs-standard '"\e[777~": redraw-current-line' &&
   bind -m emacs-standard -x '"\e[778~":__robotou_report' &&
   bind -m emacs-standard '"\e[779~":"\e[777~\e[778~"'
then
    __robotou_binding_safe=1
fi
unset __robotou_initial_bindings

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
