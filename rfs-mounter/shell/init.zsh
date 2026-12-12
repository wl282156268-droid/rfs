# rfs-run 的 zsh 集成。由 `rfs-run setup` 安装到 ~/.rfs/init.zsh，`rfs-run remove` 会删掉它。
#
# 1. 服务器上没有的命令：zsh 找不到时转给 rfs-run，由它判断你的电脑上有没有。
command_not_found_handler() { "${RFS_RUN_BIN:-rfs-run}" --nf "$@"; }

# 0. 让这个交互式 shell 自己也加载钩子（Linux）：LD_PRELOAD 是在这个 shell 启动之后才设置的，shell 自己没有加载钩子，
#    直接在挂载目录里敲的 ./build.sh 就拦截不到。用同样的参数重新启动自己一次；RFS_SHELL_REEXEC 保证只做一次。
if [[ -o interactive && -z ${RFS_SHELL_REEXEC:-} && -n ${RFS_HOOK_ROOT:-} && :${LD_PRELOAD:-}: == *librfs_hook* \
      && -r /proc/$$/maps && -r /proc/$$/cmdline ]] && [[ "$(</proc/$$/maps)" != *librfs_hook* ]]; then
  export RFS_SHELL_REEXEC=1
  __rfs_argv=("${(@0)"$(</proc/$$/cmdline)"}")
  [[ -z ${__rfs_argv[-1]} ]] && __rfs_argv[-1]=()   # cmdline 以 NUL 结尾，最后会多一个空元素
  (( ${#__rfs_argv} > 0 )) && exec -a "${__rfs_argv[1]}" /proc/$$/exe "${(@)__rfs_argv[2,-1]}"
  unset __rfs_argv
fi

# 当前目录在不在 rfs 挂载里：挂载根目录下的名字，或者 rfs-mounter 写的挂载清单里的某个挂载点（同路径挂载，挂载点本身也算）。
# 和钩子（rfs_hook.c）认的是同一份清单：$RFS_HOOK_MOUNTS，或 socket 旁边的 .mounts 文件。只用内建命令。
__rfs_in_mount() {
  [[ -n ${RFS_HOOK_ROOT:-} && $PWD == "$RFS_HOOK_ROOT"/?* ]] && return 0
  local __f __l
  for __f in "${RFS_HOOK_MOUNTS:-}" "${RFS_EXEC_SOCK:+$RFS_EXEC_SOCK.mounts}" "/tmp/rfs-exec-$EUID.sock.mounts" /tmp/rfs-exec-0.sock.mounts; do
    [[ -n $__f && -r $__f ]] || continue
    while IFS= read -r __l; do
      [[ $__l == /?* && ( $PWD == "$__l" || $PWD == "$__l"/* ) ]] && return 0
    done < "$__f"
  done
  return 1
}

# 0b. macOS：系统自带的 /bin/zsh 受 SIP 保护，加载不了钩子。换成不受保护的 zsh（rfs-run setup 找到的 Homebrew 版，$RFS_ZSH）
#     重新启动一次：交互式 shell 一开始就换；`zsh -c 命令`（Claude Code 等工具这样运行命令）只在当前目录位于挂载目录里（含同路径挂载的目录）时才换。
#     RFS_HOOK_PID 是钩子写下的“加载了钩子的进程号”，等于 $$ 就说明已经加载，不用换；__RFS_REEXEC_PID 保证同一个进程最多换一次。
if [[ $OSTYPE == darwin* && -n ${RFS_HOOK_ROOT:-} && -x ${RFS_ZSH:-} && -r ${RFS_HOOK_LIB:-} && ${RFS_HOOK_PID:-} != $$ \
      && ${__RFS_REEXEC_PID:-} != $$ && -z ${RFS_HOOK_DISABLE:-} ]]; then
  __rfs_o=()
  [[ -o login ]] && __rfs_o+=(-l)
  if [[ -o interactive && -o shinstdin && -z ${ZSH_EXECUTION_STRING:-} ]]; then
    __rfs_go=1
  elif [[ -n ${ZSH_EXECUTION_STRING:-} ]] && __rfs_in_mount; then
    __rfs_go=2
    [[ -o errexit ]] && __rfs_o+=(-e)
  fi
  if [[ -n ${__rfs_go:-} ]]; then
    # 启动这个 shell 的程序也可能受保护，DYLD_INSERT_LIBRARIES 已经被它丢掉了：补回来
    [[ :${DYLD_INSERT_LIBRARIES:-}: == *:$RFS_HOOK_LIB:* ]] || export DYLD_INSERT_LIBRARIES="$RFS_HOOK_LIB${DYLD_INSERT_LIBRARIES:+:$DYLD_INSERT_LIBRARIES}"
    export __RFS_REEXEC_PID=$$
    # 在 source 进来的文件里 $0 是文件名；ZSH_ARGZERO 才是 `zsh -c 命令 名字 参数...` 里的那个名字
    [[ $__rfs_go == 1 ]] && exec -a "${ZSH_ARGZERO:-zsh}" "$RFS_ZSH" "${__rfs_o[@]}" -i
    exec "$RFS_ZSH" "${__rfs_o[@]}" -c "$ZSH_EXECUTION_STRING" "${ZSH_ARGZERO:-zsh}" "$@"
  fi
  unset __rfs_o __rfs_go
fi

# 2. 命令历史：把 rfs-run 记下的命令放进这个 shell 的历史，按 ↑ 就能找回来，回车就能重新运行。
#    第一次只放进最近 20 条（RFS_HISTORY_IMPORT 可改），之后每次出现提示符时补上新的。关掉：RFS_HISTORY=0。
if [[ -o interactive ]]; then
  __rfs_hist_sync() {
    [[ "${RFS_HISTORY:-1}" == 0 ]] && return 0
    local f="${RFS_HISTORY_FILE:-$HOME/.rfs/history}" sz ts wh cwd cmd last
    [[ -r $f ]] || return 0
    # wc、tail 在 / 里运行：这个 shell 加载了钩子、当前目录又在挂载里时，它们会被交给你的电脑执行（钩子只看当前目录）
    [[ $f == /* ]] || f=$PWD/$f
    sz=$(cd / && wc -c < "$f" 2>/dev/null) || return 0
    sz=${sz//[[:space:]]/}
    if [[ -z ${__RFS_HIST_POS-} ]]; then
      while IFS=$'\t' read -r ts wh cwd cmd; do
        [[ -n $cmd ]] && print -sr -- "$cmd"
      done < <(cd / && tail -n "${RFS_HISTORY_IMPORT:-20}" "$f")
    elif (( sz > __RFS_HIST_POS )); then
      while IFS=$'\t' read -r ts wh cwd cmd; do
        [[ -n $cmd ]] || continue
        last=$(fc -ln -1 2>/dev/null); last=${last# }
        [[ $last == $cmd ]] || print -sr -- "$cmd"
      done < <(cd / && tail -c +$((__RFS_HIST_POS + 1)) "$f")
    fi
    typeset -g __RFS_HIST_POS=$sz
  }
  autoload -Uz add-zsh-hook 2>/dev/null && add-zsh-hook precmd __rfs_hist_sync
fi
