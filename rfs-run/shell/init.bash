# rfs-run 的 bash 集成。由 `rfs-run setup` 安装到 ~/.rfs/init.bash，`rfs-run remove` 会删掉它。
#
# 1. 服务器上没有的命令：bash 找不到时转给 rfs-run，由它判断你的电脑上有没有。
command_not_found_handle() { "${RFS_RUN_BIN:-rfs-run}" --nf "$@"; }

# 2. 命令历史：把 rfs-run 记下的命令（包括 Claude Code 等工具运行的）放进这个 shell 的历史，
#    按 ↑ 就能找回来，回车就能重新运行；第一次只放进最近 20 条（RFS_HISTORY_IMPORT 可改），之后每次出现提示符时补上新的。
#    关掉：RFS_HISTORY=0。历史文件：~/.rfs/history（RFS_HISTORY_FILE 可改）。
case $- in
  *i*)
    __rfs_hist_sync() {
      [ "${RFS_HISTORY:-1}" = 0 ] && return 0
      local f="${RFS_HISTORY_FILE:-$HOME/.rfs/history}" sz ts wh cwd cmd last
      [ -r "$f" ] || return 0
      sz=$(wc -c < "$f" 2>/dev/null) || return 0
      sz=${sz//[[:space:]]/}
      if [ -z "${__RFS_HIST_POS:-}" ]; then
        while IFS=$'\t' read -r ts wh cwd cmd; do
          [ -n "$cmd" ] && history -s -- "$cmd"
        done < <(tail -n "${RFS_HISTORY_IMPORT:-20}" "$f")
      elif [ "$sz" -gt "$__RFS_HIST_POS" ]; then
        while IFS=$'\t' read -r ts wh cwd cmd; do
          [ -n "$cmd" ] || continue
          # 你亲手敲的命令已经在历史里了：和最后一条相同就不重复放
          last=$(HISTTIMEFORMAT= history 1 2>/dev/null | sed 's/^ *[0-9]* *//')
          [ "$last" = "$cmd" ] || history -s -- "$cmd"
        done < <(tail -c +$((__RFS_HIST_POS + 1)) "$f")
      fi
      __RFS_HIST_POS=$sz
    }
    case ";${PROMPT_COMMAND:-};" in
      *";__rfs_hist_sync;"*) ;;
      *) PROMPT_COMMAND="__rfs_hist_sync${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
    ;;
esac
