let __is_escape_value = {|x| $x | str replace --all "\\" "\\\\" | str replace --all ";" "\\x3b" | str replace --all "\n" '\x0a' | str replace --all "\e" "\\x1b" | str replace --all "\a" "\\x07" }
let __is_original_PROMPT_COMMAND = if 'PROMPT_COMMAND' in $env { $env.PROMPT_COMMAND } else { "" }

let __is_update_cwd = { 
    let pwd = do $__is_escape_value $env.PWD
    $"\e]6973;CWD;($pwd)\a" 
}
let __is_custom_PROMPT_COMMAND = {
    let promptCommandType = $__is_original_PROMPT_COMMAND | describe
    mut cmd = if $promptCommandType == "closure" { do $__is_original_PROMPT_COMMAND } else { $__is_original_PROMPT_COMMAND }
    let pwd = do $__is_update_cwd
    if 'ISTERM_TESTING' in $env {
        $cmd = ""
    }
    $"\e]6973;PS\a($cmd)($pwd)"
}
$env.PROMPT_COMMAND = $__is_custom_PROMPT_COMMAND

# vi mode has indicators of its own. The defaults are the ones nu itself uses.
let __is_wrap_indicator = {|name: string, fallback: string|
    let original = if $name in $env { $env | get $name } else { $fallback }
    {||
        let indicator = if ($original | describe) == "closure" { do $original } else { $original }
        let indicator = if 'ISTERM_TESTING' in $env { "> " } else { $indicator }
        $"($indicator)\e]6973;PE\a"
    }
}
$env.PROMPT_INDICATOR = do $__is_wrap_indicator "PROMPT_INDICATOR" "> "
$env.PROMPT_INDICATOR_VI_INSERT = do $__is_wrap_indicator "PROMPT_INDICATOR_VI_INSERT" ": "
$env.PROMPT_INDICATOR_VI_NORMAL = do $__is_wrap_indicator "PROMPT_INDICATOR_VI_NORMAL" "> "
