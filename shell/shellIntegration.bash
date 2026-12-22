# This file is loaded as bash's `--init-file` in a wrapped session, through the
# generated `init.sh` in the user's `~/.bashrc`, and again whenever the user
# re-sources that file. Definitions may run twice; the hook at the end is
# installed only when it is no longer part of PROMPT_COMMAND.

# Reached from the startup files sourced below: the outer load installs the hook
# once they are done, so that it runs after everything they add.
if [ -n "${__is_integration_loading:-}" ]; then
	return 0 2>/dev/null || true
fi

# Source the user's startup files ONLY when bash skipped them because we were
# passed as `--init-file`. When this script is reached from `~/.bashrc`, bash
# is already reading that file, and sourcing it again recursed until the shell
# died (`.bashrc` -> `init.sh` -> this file -> `.bashrc` -> ...).
#
# The variable is unset immediately so nested shells — which *do* read
# `~/.bashrc` themselves — take the other branch.
if [ "${INSH_RS_BASH_INIT_FILE:-}" = "1" ]; then
	unset INSH_RS_BASH_INIT_FILE
	__is_integration_loading=1
	if [ -z "${ISTERM_LOGIN:-}" ]; then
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
	unset __is_integration_loading
fi

# bash-preexec is deliberately not loaded: nothing here needs a preexec hook,
# and loading it strips `ignorespace` from HISTCONTROL — space-prefixed
# commands were recorded — and adds subshells to every prompt (#224). When the
# user loads it themselves, the precmd hook below goes through it.

__is_escape_value() {
	# Process text byte by byte, not by codepoint. The result is left in
	# __is_escaped instead of printed, so callers need no subshell.
	if [[ "$1" != *[\\\;$'\n\e\a']* ]]; then
		__is_escaped=$1
		return
	fi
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

__is_precmd() {
	__is_update_cwd
	__is_update_prompt
}

__is_update_prompt() {
	if [[ -z "${__is_custom_PS1:-}" || "$__is_custom_PS1" != "${PS1:-}" ]]; then
        __is_original_PS1=${PS1:-}
		if [[ "${ISTERM_TESTING:-}" == "1" ]]; then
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

__is_set_status() {
	return "$1"
}

# Run the PROMPT_COMMAND elements that load number $1 replaced, each with $2 —
# the status of the user's last command — as `$?`, as bash itself does.
#
# A prompt framework can save our hook and call it from its own, and a later
# load then wraps that framework's hook. The nested call must run what the
# *earlier* load replaced, or it would call itself forever.
__is_run_prompt_commands() {
	builtin local __is_list="__is_prompt_commands_$1[@]" __is_command
	for __is_command in "${!__is_list}"; do
		__is_set_status "$2"
		eval "${__is_command:-}"
	done
}

# Sets __is_nested when one of our hooks is already running further up.
__is_run_hook() {
	__is_nested=${__is_prompt_level:+1}
	builtin local __is_prompt_level=${__is_prompt_level:-$(( __is_load_count + 1 ))}
	__is_prompt_level=$(( __is_prompt_level - 1 ))
	if (( __is_prompt_level > 0 )); then
		__is_run_prompt_commands "$__is_prompt_level" "$1"
	fi
}

__is_prompt_cmd_original() {
	builtin local __is_status=$? __is_nested
	__is_run_hook "$__is_status"
	[[ -n "$__is_nested" ]] || __is_precmd
}

# handles when a user's PROMPT_COMMAND resets their prompt after the precmd hook is triggered
__is_prompt_cmd_safe() {
	builtin local __is_status=$? __is_nested
	__is_run_hook "$__is_status"
	if [[ -z "$__is_nested" && "${PS1:-}" != "${__is_safe_PS1:-}" ]]; then
		__is_precmd
		__is_safe_PS1="$PS1"
	fi
}

# With bash-preexec the precmd hook goes through its list as well.
if [[ -n "${bash_preexec_imported:-}" && " ${precmd_functions[*]:-} " != *" __is_precmd "* ]]; then
	precmd_functions+=(__is_precmd)
fi

# Install the hook unless PROMPT_COMMAND still reaches one of ours. "Was this
# file loaded before" is the wrong question: a re-sourced `~/.bashrc` that
# assigns PROMPT_COMMAND removes the hook, and the prompt was then never marked
# again.
#
# PROMPT_COMMAND may be an array (bash 5.1+): keep every element, and unset it
# before replacing it so the remaining elements do not run a second time.
__is_prompt_command="${PROMPT_COMMAND[*]:-}"
if [[ "$__is_prompt_command" != *__is_prompt_cmd_* && "$__is_prompt_command" != *__is_precmd* ]]; then
	__is_load_count=$(( ${__is_load_count:-0} + 1 ))
	eval "__is_prompt_commands_$__is_load_count=(\${PROMPT_COMMAND[@]+\"\${PROMPT_COMMAND[@]}\"})"
	if [[ -z "${bash_preexec_imported:-}" ]]; then
		unset PROMPT_COMMAND
		if [[ -n "$__is_prompt_command" ]]; then
			PROMPT_COMMAND=__is_prompt_cmd_original
		else
			PROMPT_COMMAND=__is_precmd
		fi
	elif [[ -n "$__is_prompt_command" ]]; then
		unset PROMPT_COMMAND
		PROMPT_COMMAND=__is_prompt_cmd_safe
	fi
fi
unset __is_prompt_command

__is_precmd
