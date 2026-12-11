# rfs-run 的 bash 集成。由 `rfs-run setup` 安装到 ~/.rfs/init.bash，`rfs-run remove` 会删掉它。
#
# 1. 服务器上没有的命令：bash 找不到时转给 rfs-run，由它判断你的电脑上有没有。
command_not_found_handle() { "${RFS_RUN_BIN:-rfs-run}" --nf "$@"; }

# 0. 让这个交互式 shell 自己也加载钩子（Linux）。钩子靠 LD_PRELOAD 加载，而 LD_PRELOAD 是在这个 shell 启动之后
#    才由 ~/.profile / ~/.bashrc 设置的：shell 自己没有加载它，直接在挂载目录里敲的 ./build.sh 就拦截不到。
#    所以用同样的参数重新启动自己一次（exec，不多一层进程）。RFS_SHELL_REEXEC 保证只做一次；读 /proc 用内建命令，不启动任何程序。
if [[ $- == *i* && -z ${RFS_SHELL_REEXEC:-} && -n ${RFS_HOOK_ROOT:-} && :${LD_PRELOAD:-}: == *librfs_hook* \
      && -r /proc/$$/maps && -r /proc/$$/cmdline ]] && [[ "$(</proc/$$/maps)" != *librfs_hook* ]]; then
  export RFS_SHELL_REEXEC=1
  # mapfile -d 需要 bash 4.4；更老的 bash 就不重启，照旧（只是这个 shell 里直接敲的命令拦截不到）
  if mapfile -d '' -t __rfs_argv < /proc/$$/cmdline 2>/dev/null && [[ ${#__rfs_argv[@]} -gt 0 ]]; then
    exec -a "${__rfs_argv[0]}" /proc/$$/exe "${__rfs_argv[@]:1}"
  fi
  unset __rfs_argv
fi

# 2. 命令历史：把 rfs-run 记下的命令（包括 Claude Code 等工具运行的）放进这个 shell 的历史，
#    按 ↑ 就能找回来，回车就能重新运行；第一次只放进最近 20 条（RFS_HISTORY_IMPORT 可改），之后每次出现提示符时补上新的。
#    关掉：RFS_HISTORY=0。历史文件：~/.rfs/history（RFS_HISTORY_FILE 可改）。
case $- in
  *i*)
    __rfs_hist_sync() {
      [ "${RFS_HISTORY:-1}" = 0 ] && return 0
      local f="${RFS_HISTORY_FILE:-$HOME/.rfs/history}" sz ts wh cwd cmd last
      [ -r "$f" ] || return 0
      # 下面用到的 wc、tail、sed 都在 / 里运行：这个 shell 加载了钩子、当前目录又在挂载里时，
      # 它们会被当成“挂载目录里的命令”交给你的电脑执行（又慢，又会被记进命令历史）。钩子只看当前目录，换到 / 就不拦截了。
      case $f in /*) ;; *) f=$PWD/$f ;; esac
      sz=$(cd / && wc -c < "$f" 2>/dev/null) || return 0
      sz=${sz//[[:space:]]/}
      if [ -z "${__RFS_HIST_POS:-}" ]; then
        while IFS=$'\t' read -r ts wh cwd cmd; do
          [ -n "$cmd" ] && history -s -- "$cmd"
        done < <(cd / && tail -n "${RFS_HISTORY_IMPORT:-20}" "$f")
      elif [ "$sz" -gt "$__RFS_HIST_POS" ]; then
        while IFS=$'\t' read -r ts wh cwd cmd; do
          [ -n "$cmd" ] || continue
          # 你亲手敲的命令已经在历史里了：和最后一条相同就不重复放
          last=$(cd / && HISTTIMEFORMAT= history 1 2>/dev/null | sed 's/^ *[0-9]* *//')
          [ "$last" = "$cmd" ] || history -s -- "$cmd"
        done < <(cd / && tail -c +$((__RFS_HIST_POS + 1)) "$f")
      fi
      __RFS_HIST_POS=$sz
    }
    case ";${PROMPT_COMMAND:-};" in
      *";__rfs_hist_sync;"*) ;;
      *) PROMPT_COMMAND="__rfs_hist_sync${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
    ;;
esac
