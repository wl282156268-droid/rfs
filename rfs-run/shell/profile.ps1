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
