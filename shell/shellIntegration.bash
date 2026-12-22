# Idempotency guard. This file is loaded as bash's `--init-file` in a wrapped
# session, and may also be sourced from `~/.bashrc` via the generated
# `init.sh`. Without this guard the second load re-registers every prompt hook.
if [ -n "${__is_integration_loaded:-}" ]; then
	return 0 2>/dev/null || true
fi
__is_integration_loaded=1

# Source the user's startup files ONLY when bash skipped them because we were
# passed as `--init-file`. When this script is reached from `~/.bashrc`, bash
# is already reading that file, and sourcing it again recursed until the shell
# died (`.bashrc` -> `init.sh` -> this file -> `.bashrc` -> ...).
#
# The variable is unset immediately so nested shells — which *do* read
# `~/.bashrc` themselves — take the other branch.
if [ "${INSH_RS_BASH_INIT_FILE:-}" = "1" ]; then
	unset INSH_RS_BASH_INIT_FILE
	if [ -z "$ISTERM_LOGIN" ]; then
		if [ -r ~/.bashrc ]; then
			. ~/.bashrc
		fi
	else
		# An interactive login bash ignores --init-file, so we are never
		# spawned with --login; replay the login startup sequence here.
		if [ -r /etc/profile ]; then
			. /etc/profile
		fi
		# execute the first that exists
		if [ -r ~/.bash_profile ]; then
			. ~/.bash_profile
		elif [ -r ~/.bash_login ]; then
			. ~/.bash_login
		elif [ -r ~/.profile ]; then
			. ~/.profile
		fi
	fi
fi

# bash-preexec is deliberately not loaded: nothing here needs a preexec hook,
# and loading it strips `ignorespace` from HISTCONTROL — space-prefixed
# commands were recorded — and adds subshells to every prompt (#224). When the
# user loads it themselves, the precmd hook below goes through it.

__is_escape_value() {
	# Process text byte by byte, not by codepoint. The result is left in
	# __is_escaped instead of printed, so callers need no subshell.
	builtin local LC_ALL=C str="${1}" i byte token out=''

	for (( i=0; i < "${#str}"; ++i )); do
		byte="${str:$i:1}"

		# Escape backslashes and semi-colons
		if [ "$byte" = "\\" ]; then
			token="\\\\"
		elif [ "$byte" = ";" ]; then
			token="\\x3b"
		elif [ "$byte" = $'\n' ]; then
			token="\x0a"
		elif [ "$byte" = $'\e' ]; then
			token="\\x1b"
		elif [ "$byte" = $'\a' ]; then
			token="\\x07"
		else
			token="$byte"
		fi

		out+="$token"
	done

	__is_escaped=$out
}

__is_update_cwd() {
	__is_escape_value "$PWD"
	builtin printf '\e]6973;CWD;%s\a' "$__is_escaped"
}

if [[ -n "${bash_preexec_imported:-}" ]]; then
    precmd_functions+=(__is_precmd)
fi

__is_precmd() {
	__is_update_cwd
	__is_update_prompt
}

__is_update_prompt() {
	if [[ "$__is_custom_PS1" == "" || "$__is_custom_PS1" != "$PS1" ]]; then
        __is_original_PS1=$PS1
		if [[ $ISTERM_TESTING == "1" ]]; then
			__is_original_PS1="> "
		fi
        # Prompt escapes rather than command substitutions: no subshell.
        __is_custom_PS1="\[\e]6973;PS\a\]$__is_original_PS1\[\e]6973;PE\a\]"
        PS1="$__is_custom_PS1"
    fi
	# What is typed at a continuation prompt belongs to the same command.
	if [[ -z "${__is_custom_PS2:-}" || "$__is_custom_PS2" != "${PS2:-}" ]]; then
		__is_custom_PS2="\[\e]6973;PC\a\]${PS2:-}\[\e]6973;PE\a\]"
		PS2="$__is_custom_PS2"
	fi
}

__is_prompt_cmd_original() {
	for cmd in "${__is_original_prompt_command[@]}"; do
		eval "${cmd:-}"
	done
	__is_precmd
}

# handles when a user's PROMPT_COMMAND resets their prompt after the precmd hook is triggered
__is_prompt_cmd_safe() {
	for cmd in "${__is_original_prompt_command[@]}"; do
		eval "${cmd:-}"
	done
	if [[ "$PS1" != "$__is_safe_PS1" ]]; then 
		__is_precmd
		__is_safe_PS1="$PS1"
	fi
}

# PROMPT_COMMAND may be an array (bash 5.1+): keep every element, and unset it
# before replacing it so the remaining elements do not run a second time.
__is_original_prompt_command=("${PROMPT_COMMAND[@]}")
if [[ -z "${bash_preexec_imported:-}" ]]; then
	unset PROMPT_COMMAND
	if [[ -n "${__is_original_prompt_command:-}" && "${__is_original_prompt_command:-}" != "__is_precmd" ]]; then
		PROMPT_COMMAND=__is_prompt_cmd_original
	else
		PROMPT_COMMAND=__is_precmd
	fi
else
	if [[ -n "${__is_original_prompt_command:-}" && "${__is_original_prompt_command:-}" != "__is_precmd" ]]; then
		unset PROMPT_COMMAND
		PROMPT_COMMAND=__is_prompt_cmd_safe
	fi
fi

__is_precmd