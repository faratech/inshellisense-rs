# This file can be sourced several times in one session: by the wrapper's rc
# file, by the init line in the user's own, and again whenever the user
# re-sources that one. Everything here may run twice; only the zle-line-init
# wrapper below must not wrap itself (#220).
autoload -U add-zsh-hook

__is_prompt_start() {
	# At PS2 the line being edited continues the ones before it.
	if [[ "${CONTEXT:-}" == cont ]]; then
		builtin printf '\e]6973;PC\a'
	else
		builtin printf '\e]6973;PS\a'
	fi
}

__is_prompt_end() {
	builtin printf '\e]6973;PE\a'
}

__is_escape_value() {
	builtin emulate -L zsh

	# The result is left in __is_escaped, so callers need no subshell.
	typeset -g __is_escaped=$1
	[[ "$1" == *[\\\;$'\n\e\a']* ]] || return 0

	# Process text byte by byte, not by codepoint.
	builtin local LC_ALL=C str="$1" i byte token out=''

	for (( i = 0; i < ${#str}; ++i )); do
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
	if [[ "${ISTERM_TESTING:-}" == "1" ]]; then
		PS1=$'%{\e]6973;PS\a%}> %{\e]6973;PE\a%}'
	fi
}

# Wrap zle-line-init unless our wrapper is still the installed widget. "Was this
# file loaded before" is the wrong question: a framework in a re-sourced rc file
# defines its own zle-line-init over ours, and the prompt was then never marked
# again. Each wrapper gets its own number, so one that a framework saved and
# calls from its widget still reaches the widget it wrapped, not itself.
if [[ "${widgets[zle-line-init]:-}" != "user:__is_zle_line_init_${__is_line_init_count:-0}" ]]; then
	typeset -gi __is_line_init_count=$(( ${__is_line_init_count:-0} + 1 ))
	if (( ${+widgets[zle-line-init]} )); then
		zle -A zle-line-init __is_orig_zle_line_init_$__is_line_init_count
	fi
	functions[__is_zle_line_init_$__is_line_init_count]="__is_line_init $__is_line_init_count"
	zle -N zle-line-init __is_zle_line_init_$__is_line_init_count
fi

__is_line_init() {
	# Inside another of our wrappers: that one marks the prompt.
	if (( ${__is_line_init_active:-0} )); then
		if (( ${+widgets[__is_orig_zle_line_init_$1]} )); then
			zle __is_orig_zle_line_init_$1
		fi
		return
	fi
	local __is_line_init_active=1
	__is_prompt_start
	if (( ${+widgets[__is_orig_zle_line_init_$1]} )); then
		zle __is_orig_zle_line_init_$1
	fi
	__is_prompt_end
}

add-zsh-hook precmd __is_precmd
