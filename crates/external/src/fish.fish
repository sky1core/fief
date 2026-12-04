builtin status is-interactive; or builtin return

function _fief_hex
    builtin printf '%s' "$argv[1]" | command /usr/bin/od -An -v -tx1 | builtin string replace -ar '[[:space:]]' ''
end

function _fief_command_name
    builtin string match -qr '\n' -- "$argv[1]"; and builtin return 1
    builtin set -l expect 1
    builtin set -l candidate
    for word in (builtin string match -ar '[^ \t]+' -- "$argv[1]")
        switch "$word"
            case ';' '&&' '||' '|' '|&' '&'
                builtin set expect 1
                builtin continue
        end
        builtin string match -qr '^(?:[A-Za-z0-9_./:@%+=,-]|[^\x00-\x7f\p{Cc}])+$' -- "$word"; or builtin return 1
        builtin test "$expect" = 1; or builtin continue
        builtin string match -qr '^[A-Za-z_][A-Za-z0-9_]*[+]?=' -- "$word"; and builtin continue
        switch "$word"
            case and or
                builtin continue
            case begin if else for while switch case function end time not '!' command builtin exec
                builtin return 1
            case fg '%*'
                builtin return 1
        end
        builtin set expect 0
        if not builtin string match -q '*/*' -- "$word"
            builtin test "$word" = cd; and builtin continue
            if not builtin functions --query -- "$word"
                builtin contains -- "$word" (builtin -n); and builtin continue
                command -s -- "$word" >/dev/null; or builtin return 1
            end
        end
        builtin set -q candidate[1]; and builtin return 1
        builtin set candidate (builtin string replace -r '^.*/' '' -- "$word")
    end
    builtin set -q candidate[1]; and builtin printf '%s' "$candidate"
end

function _fief_newest_job_stopped
    builtin set -l pids (builtin jobs -lp)
    builtin set -q pids[1]; or builtin return 1
    builtin contains -- "$last_pid" $pids; and builtin return 1
    for pid in $pids
        builtin contains -- "$pid" $_fief_jobs_before; and builtin return 1
    end
    command /bin/ps -o stat= -p (builtin string join ',' $pids) 2>/dev/null |
        builtin string match -qr '^[ \t]*T'
end

function _fief_wrap_history_filter
    builtin string match -q '3.*' -- "$version"; and builtin return
    builtin functions --query fish_should_add_to_history; or builtin return
    builtin test (builtin functions --details fish_should_add_to_history) != (builtin status filename); or builtin return
    builtin functions --erase _fief_user_history_filter
    builtin functions --copy fish_should_add_to_history _fief_user_history_filter; or builtin return

    function fish_should_add_to_history
        _fief_user_history_filter $argv
        builtin set -l result $status
        if builtin status is-command-substitution; and not builtin status is-interactive
            builtin set --global --unexport _fief_history_status $result
        end
        builtin return $result
    end
end

function _fief_history_includes
    builtin test -z "$fish_private_mode"; or builtin return 1
    if builtin set -q _fief_history_status
        builtin test "$_fief_history_status" = 0
    else if not builtin string match -q '3.*' -- "$version"; and builtin functions --query fish_should_add_to_history
        builtin return 1
    else
        not builtin string match -q ' *' -- "$argv[1]"
    end
end

function _fief_preexec --on-event fish_preexec
    builtin set -l include_line 0
    _fief_history_includes "$argv[1]"; and builtin set include_line 1
    builtin set -eg _fief_history_status
    if builtin test "$include_line" = 1
        builtin string match -qr '^[[:space:]]*(?:(?:builtin|command)[[:space:]]+(?:--[[:space:]]+)?)*(?:fg([[:space:];|&<>]|$)|%)' -- "$argv[1]"; and builtin return
    end
    builtin set -l cwd (builtin string join '' (_fief_hex "$PWD"))
    builtin set -l line "$argv[1]"
    builtin set -l fields ''
    builtin set -l event start
    if builtin test "$include_line" = 1; and builtin test (builtin string length -- "$line") -le 16384
        builtin set -l hex (builtin string join '' (_fief_hex "$line"))
        if builtin test (builtin string length -- "$hex") -le 32768
            builtin set fields ":cmd=$hex"
            builtin set -l name (_fief_command_name "$line")
            if builtin set -q name[1]
                builtin set -l encoded_name (builtin string join '' (_fief_hex "$name"))
                builtin set fields "$fields:name=$encoded_name"
            end
        end
    end
    builtin set --global --unexport _fief_jobs_before (builtin jobs -p)
    if builtin test "$include_line" = 0
        builtin set event excluded
        builtin set --global --unexport _fief_last_pid "$last_pid"
    end
    builtin set --global --unexport _fief_status_generation $status_generation
    builtin set --global --unexport _fief_running 1
    builtin printf '\e]7502;event=%s:nonce=%s:cwd=%s%s\e\134' \
        "$event" "$_fief_nonce" "$cwd" "$fields" >/dev/tty
end

function _fief_postexec --on-event fish_postexec
    builtin set -l exit_status $status
    builtin set -q _fief_running; or builtin return
    builtin set --global --unexport _fief_end_status ":status=$exit_status"
    if builtin test "$status_generation" = "$_fief_status_generation"; and _fief_newest_job_stopped
        builtin set --global --unexport _fief_end_status ''
    end
    if builtin set -q _fief_last_pid
        builtin set -l pids (builtin jobs -p)
        if builtin test -n "$last_pid"; and builtin test "$last_pid" != "$_fief_last_pid"; and not builtin contains -- "$last_pid" $pids
            builtin set -a pids "$last_pid"
        end
        for pid in $pids
            if not builtin contains -- "$pid" $_fief_jobs_before
                builtin printf '\e]7502;event=job:nonce=%s:pid=%s\e\134' "$_fief_nonce" "$pid" >/dev/tty
            end
        end
        builtin set -eg _fief_last_pid
    end
    builtin set -eg _fief_running _fief_jobs_before _fief_status_generation
end

function _fief_prompt --on-event fish_prompt
    builtin set -eg _fief_history_status
    _fief_wrap_history_filter
    if not builtin set -q _fief_reported_cwd; or builtin test "$_fief_reported_cwd" != "$PWD"
        builtin set --global --unexport _fief_reported_cwd_hex (builtin string join '' (_fief_hex "$PWD"))
        builtin set --global --unexport _fief_reported_cwd "$PWD"
    end
    builtin printf '\e]7502;event=cwd:nonce=%s:cwd=%s\e\134' "$_fief_nonce" "$_fief_reported_cwd_hex" >/dev/tty
    if not builtin set -q _fief_end_status
        if builtin set -q _fief_first_prompt
            builtin set -eg _fief_first_prompt
            builtin printf '\e]7502;event=end:nonce=%s\e\134' "$_fief_nonce" >/dev/tty
        end
        builtin return
    end
    builtin printf '\e]7502;event=end:nonce=%s%s\e\134' \
        "$_fief_nonce" "$_fief_end_status" >/dev/tty
    if builtin string match -q '3.*' -- "$version"; or begin
            builtin status test-feature mark-prompt
            builtin test $status -eq 1
        end
        builtin printf '\e]133;A\e\134' >/dev/tty
    end
    builtin set -eg _fief_end_status
end

builtin set --global --unexport _fief_first_prompt 1
builtin return 0
