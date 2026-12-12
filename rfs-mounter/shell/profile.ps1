# rfs-run 的 PowerShell 集成：把 rfs-run 记下的命令放进 PSReadLine 的历史，按 ↑ 就能找回并重新运行。
# 由 `rfs-run.exe setup` 写进 PowerShell 的 profile.ps1，`rfs-run.exe remove` 会去掉。关掉：$env:RFS_HISTORY = '0'。
$script:RfsHistFile = if ($env:RFS_HISTORY_FILE) { $env:RFS_HISTORY_FILE } else { Join-Path $env:USERPROFILE '.rfs\history' }
$script:RfsHistPos = -1
function script:Sync-RfsHistory {
  try {
    if ($env:RFS_HISTORY -eq '0') { return }
    if (-not (Test-Path -LiteralPath $script:RfsHistFile)) { return }
    $all = @(Get-Content -LiteralPath $script:RfsHistFile -Encoding UTF8)
    $n = $all.Count
    if ($script:RfsHistPos -lt 0) {
      $take = if ($env:RFS_HISTORY_IMPORT) { [int]$env:RFS_HISTORY_IMPORT } else { 20 }
      $new = $all | Select-Object -Last $take
    } elseif ($n -gt $script:RfsHistPos) {
      $new = $all[$script:RfsHistPos..($n - 1)]
    } else {
      $new = @()
    }
    foreach ($line in $new) {
      $parts = $line -split "`t", 4
      if ($parts.Count -ge 4 -and $parts[3]) {
        [Microsoft.PowerShell.PSConsoleReadLine]::AddToHistory($parts[3])
      }
    }
    $script:RfsHistPos = $n
  } catch { }
}
if (Get-Command Get-PSReadLineOption -ErrorAction SilentlyContinue) {
  $script:RfsOrigPrompt = $function:prompt
  function global:prompt {
    script:Sync-RfsHistory
    if ($script:RfsOrigPrompt) { & $script:RfsOrigPrompt } else { "PS $($executionContext.SessionState.Path.CurrentLocation)> " }
  }
}

# 在挂载目录里按路径启动的程序（.\target\debug\app.exe、R:\alice\tools\x.exe）交给你的电脑运行，和 Linux 上的钩子一样。
# 用的是 PowerShell 自带的“命令查找之后”回调，不注入任何东西：只在找到的程序（.exe/.bat/.cmd）位于挂载目录里时，
# 改成 `rfs-run.exe -- <完整路径> 参数...`；按名字找到的命令照旧交给 PATH 里的代理。关掉：$env:RFS_HOOK_DISABLE = '1'。
# RFS_HOOK_ROOT / RFS_RUN_BIN 由 rfs-run setup 写在这一段的前面。cmd.exe、Git Bash 里没有这个能力，请用 rfs-run .\app.exe。
if ($env:RFS_HOOK_ROOT -and $env:RFS_RUN_BIN -and $ExecutionContext.InvokeCommand.PSObject.Properties['PostCommandLookupAction']) {
  $global:RfsHookRoot = $env:RFS_HOOK_ROOT.TrimEnd('\', '/') + '\'
  $global:RfsHookPrev = $ExecutionContext.InvokeCommand.PostCommandLookupAction
  $ExecutionContext.InvokeCommand.PostCommandLookupAction = {
    param($name, $e)
    if ($global:RfsHookPrev) { try { & $global:RfsHookPrev $name $e } catch { } }
    try {
      if ($env:RFS_HOOK_DISABLE -or $env:RFS_RUN_BYPASS -or $e.StopSearch) { return }
      $cmd = $e.Command
      if ($cmd -isnot [System.Management.Automation.ApplicationInfo]) { return }
      $p = $cmd.Path
      if (-not $p -or -not $p.StartsWith($global:RfsHookRoot, [System.StringComparison]::OrdinalIgnoreCase)) { return }
      $run = $env:RFS_RUN_BIN
      if (-not (Test-Path -LiteralPath $run -PathType Leaf)) { return }
      $e.CommandScriptBlock = {
        if ($MyInvocation.ExpectingInput) { $input | & $run -- $p @args } else { & $run -- $p @args }
      }.GetNewClosure()
      $e.StopSearch = $true
    } catch { }
  }
}
