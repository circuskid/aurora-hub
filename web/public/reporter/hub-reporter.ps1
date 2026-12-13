<#
.SYNOPSIS
  Aurora Hub agent task reporter: tells the team's Hub which Aurora tasks
  (worktrees) are open on this PC, so they show in "Work in progress".

.DESCRIPTION
  Every minute it lists the worktrees of your Aurora Viewer checkout (the
  ones new-task.ps1 makes in ../work/) and sends, for each: the folder name,
  the branch, the last commit's time and subject, how many files are changed,
  when one last changed, and how many commits are ahead of origin/main.
  No paths, no file names, no code. It only reads git: it never changes your
  repository. A finished task disappears when end-task.ps1 removes its
  worktree.

  Work you keep to yourself stays off the Hub: list it in reporter.json as
  "privateBranches" (patterns, * for any run of characters) and
  "privatePaths" (files or folders). A worktree, or the checkout itself, on a
  matching branch or holding one of the paths is not sent, nor are its
  Claude sessions.

  It needs a "report" token from the Hub (Settings), which can only send these
  reports and reads nothing. The token is kept in your own settings folder,
  never in a repository.

  Works with Windows PowerShell 5.1 and PowerShell 7 (Windows, Linux, macOS).

.EXAMPLE
  ./hub-reporter.ps1 -Setup -Hub https://hub.example.org
  Asks for the token and your Aurora folder, checks them with one report,
  then starts the reporter with your session (Windows: a scheduled task at
  logon; Linux: a systemd user service; macOS: a launch agent).

.EXAMPLE
  ./hub-reporter.ps1 -InstallHook
  Adds the reporter's hook to your own Claude Code settings (a backup is kept),
  so your Claude sessions show under their task: working, waiting for you, or
  idle. -UninstallHook removes it. Only the session's state and times are
  sent: never a prompt or a transcript.

.EXAMPLE
  ./hub-reporter.ps1 -Status
  Shows the settings (token masked), whether it runs, and what it would send.

.EXAMPLE
  ./hub-reporter.ps1 -Uninstall
  Stops it and removes it from your session; offers to delete the settings.
#>
[CmdletBinding()]
param(
  [switch]$Setup,
  [switch]$Run,
  [switch]$Once,
  [switch]$Status,
  [switch]$Hook,
  [switch]$Uninstall,
  [switch]$InstallHook,
  [switch]$UninstallHook,
  # Answer yes to the questions (-InstallHook, -Uninstall).
  [switch]$Yes,
  # The Hub's address, for -Setup.
  [string]$Hub,
  # Where the settings live (tests); default: %APPDATA%\aurora-hub or ~/.config/aurora-hub.
  [string]$ConfigDir
)

$ErrorActionPreference = 'Stop'
$Version = '10'
$TaskName = 'Aurora Hub reporter'
$ServiceName = 'aurora-hub-reporter'

# Windows PowerShell 5.1 knows no $IsWindows.
$OnWindows = ($PSVersionTable.PSEdition -eq 'Desktop') -or $IsWindows
$OnMac = (-not $OnWindows) -and $IsMacOS

# git prints UTF-8: read it as such (accented commit subjects, file names).
try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { }
# Windows PowerShell 5.1 may not offer TLS 1.2 by default.
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch { }

function Get-ConfigDir {
  if ($ConfigDir) { return $ConfigDir }
  if ($env:AURORA_HUB_REPORTER_DIR) { return $env:AURORA_HUB_REPORTER_DIR }
  if ($OnWindows) { return (Join-Path $env:APPDATA 'aurora-hub') }
  $base = $env:XDG_CONFIG_HOME
  if (-not $base) { $base = Join-Path $HOME '.config' }
  return (Join-Path $base 'aurora-hub')
}

$Dir = Get-ConfigDir
$ConfigFile = Join-Path $Dir 'reporter.json'
$LogFile = Join-Path $Dir 'reporter.log'
$AgentDir = Join-Path $Dir 'agent'
$SessionDir = Join-Path $Dir 'sessions'
# The Claude Code events the hook listens to.
$HookEvents = @('SessionStart', 'UserPromptSubmit', 'Notification', 'Stop', 'SessionEnd')
# And PostToolUse, for `gh pr` commands only (in the background): which PR a session reviews.
$PrHookEvent = 'PostToolUse'
# A session idle this long is no longer shown; its file goes after a week.
$SessionHideHours = 12
# The Hub takes at most this many tasks per PC: the most recently active ones go.
$MaxTasks = 100
# And this many Claude sessions per task (and in the main checkout).
$MaxSessions = 20
$Installed = Join-Path $Dir 'hub-reporter.ps1'

function Write-Log([string]$Message) {
  try {
    if ((Test-Path $LogFile) -and (Get-Item $LogFile).Length -gt 200KB) {
      $keep = Get-Content $LogFile -Tail 200
      Set-Content -Path $LogFile -Value $keep -Encoding UTF8
    }
    Add-Content -Path $LogFile -Value ('{0} {1}' -f (Get-Date).ToString('s'), $Message) -Encoding UTF8
  } catch { }
}

function Read-Config {
  if (-not (Test-Path $ConfigFile)) { return $null }
  return (Get-Content $ConfigFile -Raw -Encoding UTF8 | ConvertFrom-Json)
}

function Save-Config($Config) {
  $json = $Config | ConvertTo-Json
  if ($OnWindows) {
    # %APPDATA% is already private to its user.
    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    [IO.File]::WriteAllText($ConfigFile, $json, (New-Object Text.UTF8Encoding $false))
    return
  }
  # The token is in there: neither the folder nor the file may be readable by
  # anyone else, not even for the moment between writing and a chmod.
  if (-not (Test-Path -LiteralPath $Dir)) { & mkdir -p -m 700 -- $Dir }
  # No `--` here: BSD chmod (macOS) reads it as a file once the mode is given; $Dir is absolute.
  & chmod 700 $Dir
  if ($LASTEXITCODE -ne 0) { throw "Could not make $Dir private to you: the token was not saved." }
  $tmp = Join-Path $Dir ('.reporter.json.' + [Guid]::NewGuid().ToString('N'))
  & sh -c 'umask 077 && : > "$1"' sh $tmp
  if ($LASTEXITCODE -ne 0) { throw "Could not create $tmp`: the token was not saved." }
  try {
    [IO.File]::WriteAllText($tmp, $json, (New-Object Text.UTF8Encoding $false))
    # A rename: the file appears whole, with the temp file's mode (an older
    # reporter's world-readable file is replaced, not rewritten).
    [IO.File]::Move($tmp, $ConfigFile, $true)
  } finally {
    if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
  }
}

# The token goes in an Authorization header: never over plain HTTP, but for a
# Hub on this very PC (local development, the e2e server). IsLoopback, not a
# text comparison: PowerShell compares strings by culture, where look-alike
# characters can pass for "localhost".
function Test-HubAddress([string]$Address) {
  $uri = $null
  if (-not [Uri]::TryCreate($Address, [UriKind]::Absolute, [ref]$uri)) { return $false }
  if ($uri.Scheme -eq 'https') { return $true }
  return ($uri.Scheme -eq 'http' -and $uri.IsLoopback)
}

function Assert-HubAddress([string]$Address) {
  if (-not (Test-HubAddress $Address)) {
    throw "The Hub address $Address is not https: the token would cross the network in clear. Run this script with -Setup -Hub https://… (plain http only works for localhost)."
  }
}

function Invoke-Git([string]$Path, [string[]]$GitArgs) {
  # Windows PowerShell 5.1 turns a native command's stderr into errors: with
  # 'Stop', a git warning would end the script.
  $ErrorActionPreference = 'Continue'
  $out = & git -C $Path @GitArgs 2>$null
  if ($LASTEXITCODE -ne 0) { return $null }
  return $out
}

function ConvertTo-Iso($Date) {
  if ($null -eq $Date) { return $null }
  return ([DateTime]$Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
}

# The main checkout, from any folder of it or of one of its worktrees.
function Resolve-Repo([string]$Path) {
  $common = Invoke-Git $Path @('rev-parse', '--path-format=absolute', '--git-common-dir')
  if (-not $common) { return $null }
  return (Split-Path ([string]$common).Trim() -Parent)
}

# The worktrees other than the main checkout: each is a task.
function Get-Worktrees([string]$Repo) {
  $lines = Invoke-Git $Repo @('worktree', 'list', '--porcelain')
  $list = New-Object System.Collections.ArrayList
  if (-not $lines) { return , $list }
  $current = $null
  foreach ($line in @($lines) + @('')) {
    if ($line -like 'worktree *') {
      $current = @{ Path = $line.Substring(9); Branch = $null }
    } elseif ($line -like 'branch refs/heads/*' -and $current) {
      $current.Branch = $line.Substring(18)
    } elseif ($line -eq '' -and $current) {
      [void]$list.Add($current)
      $current = $null
    }
  }
  # The first one is the main checkout.
  if ($list.Count -gt 0) { $list.RemoveAt(0) }
  return , $list
}

# Cut as the Hub cuts (200 characters): %s is a commit's whole first
# paragraph, and 100 long ones would pass the Hub's size limit.
function Limit-Text([string]$Text) {
  if ($Text.Length -le 200) { return $Text }
  return $Text.Substring(0, 199) + [char]0x2026
}

function Get-TaskInfo($Worktree, [string]$Base) {
  $path = $Worktree.Path
  $name = Split-Path $path -Leaf
  $task = [ordered]@{ name = $name; branch = Limit-Text $Worktree.Branch }

  # Time, commit, parents and subject: a review checkout holds the PR's head commit.
  $log = Invoke-Git $path @('log', '-1', '--format=%cI%x1f%H%x1f%P%x1f%s')
  if ($log) {
    $parts = ([string]@($log)[0]).Split([char]0x1f, 4)
    $task.lastCommitAt = ConvertTo-Iso ([DateTimeOffset]::Parse($parts[0]).UtcDateTime)
    if ($parts.Count -gt 1 -and $parts[1]) { $task.head = $parts[1] }
    if ($parts.Count -gt 2 -and $parts[2]) { $task.parents = @($parts[2].Split(' ') | Where-Object { $_ } | Select-Object -First 4) }
    if ($parts.Count -gt 3) { $task.lastCommit = Limit-Text $parts[3] }
  }

  $ahead = Invoke-Git $path @('rev-list', '--count', "$Base..HEAD")
  if ($ahead) { $task.ahead = [int]([string]@($ahead)[0]) }

  # Changed files (with -z: no quoting, renames give "R  new\0old").
  $raw = Invoke-Git $path @('status', '--porcelain=v1', '-z', '--untracked-files=all')
  $files = New-Object System.Collections.ArrayList
  if ($raw) {
    $tokens = ([string]::Join("`n", @($raw))).Split([char]0)
    for ($i = 0; $i -lt $tokens.Count; $i++) {
      $t = $tokens[$i]
      if ($t.Length -lt 4 -or $t[2] -ne ' ') { continue }
      [void]$files.Add($t.Substring(3))
      if ($t[0] -eq 'R' -or $t[0] -eq 'C') { $i++ }
    }
  }
  $task.changedFiles = $files.Count
  $newest = $null
  foreach ($f in ($files | Select-Object -First 500)) {
    $full = Join-Path $path $f
    if (Test-Path -LiteralPath $full -PathType Leaf) {
      $at = (Get-Item -LiteralPath $full -Force).LastWriteTimeUtc
      if ($null -eq $newest -or $at -gt $newest) { $newest = $at }
    }
  }
  if ($newest) { $task.lastChangeAt = ConvertTo-Iso $newest }

  # The Claude Code hook's mark (-Hook), when installed.
  $mark = Join-Path $AgentDir $name
  if (Test-Path -LiteralPath $mark) { $task.agentAt = ConvertTo-Iso (Get-Item -LiteralPath $mark).LastWriteTimeUtc }
  return $task
}

# ConvertFrom-Json in PowerShell 7 turns ISO strings into dates; 5.1 doesn't.
function ConvertTo-Utc($Value) {
  if ($null -eq $Value -or $Value -eq '') { return $null }
  if ($Value -is [DateTime]) { return $Value.ToUniversalTime() }
  return [DateTimeOffset]::Parse([string]$Value).UtcDateTime
}

# The sessions the hook recorded, by where they run: a task's folder name, or '' for the main checkout.
function Get-Sessions {
  $byWhere = @{}
  if (-not (Test-Path $SessionDir)) { return $byWhere }
  $now = [DateTime]::UtcNow
  foreach ($f in (Get-ChildItem -Path $SessionDir -Filter '*.json')) {
    try {
      $x = Get-Content -LiteralPath $f.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
      $at = ConvertTo-Utc $x.at
    } catch {
      Remove-Item -LiteralPath $f.FullName -ErrorAction SilentlyContinue
      continue
    }
    # The transcript's time only (never its content): Claude writes it all through a turn.
    $last = $at
    $transcript = [string]$x.transcript
    if ($transcript -and (Test-Path -LiteralPath $transcript)) {
      $written = (Get-Item -LiteralPath $transcript).LastWriteTimeUtc
      if ($written -gt $last) { $last = $written }
    }
    $age = $now - $last
    if ($age.TotalDays -gt 7) { Remove-Item -LiteralPath $f.FullName -ErrorAction SilentlyContinue; continue }
    if ($age.TotalHours -gt $SessionHideHours) { continue }
    $state = [string]$x.state
    # After a permission prompt the turn goes on with no hook: written since means working again.
    if ($state -eq 'waiting' -and $last -gt $at.AddSeconds(10)) { $state = 'working' }
    $where = [string]$x.where
    if (-not $byWhere.ContainsKey($where)) { $byWhere[$where] = New-Object System.Collections.ArrayList }
    [void]$byWhere[$where].Add([ordered]@{
        id        = [string]$x.id
        state     = $state
        startedAt = ConvertTo-Iso (ConvertTo-Utc $x.startedAt)
        lastAt    = ConvertTo-Iso $last
        pr        = if ($x.pr) { [int]$x.pr } else { $null }
        waitingFor = if ($state -eq 'waiting' -and $x.waitingFor) { [string]$x.waitingFor } else { $null }
      })
  }
  # Cut to what the Hub takes: those not idle first (a session waiting for
  # you always shows), then the most recent.
  foreach ($where in @($byWhere.Keys)) {
    $byWhere[$where] = @($byWhere[$where] |
        Sort-Object -Property @{ Expression = { $_.state -eq 'idle' } }, @{ Expression = { [string]$_.lastAt }; Descending = $true } |
        Select-Object -First $MaxSessions)
  }
  return $byWhere
}

# The repository the Hub follows ("Aurora-Viewer/Aurora-Viewer"): asked once
# from the Hub, else the one saved at setup.
$script:HubRepo = $null
function Get-ExpectedRepo($Config) {
  if ($script:HubRepo) { return $script:HubRepo }
  try {
    Assert-HubAddress $Config.hub
    $r = Invoke-RestMethod -Uri ($Config.hub.TrimEnd('/') + '/api/work/repo') -Headers @{ Authorization = "Bearer $($Config.token)" } -TimeoutSec 20
    if ($r.owner -and $r.name) { $script:HubRepo = "$($r.owner)/$($r.name)"; return $script:HubRepo }
  } catch { }
  if ($Config.githubRepo) { return [string]$Config.githubRepo }
  return 'Aurora-Viewer/Aurora-Viewer'
}

# True when one of the checkout's remotes is that GitHub repository (a clone
# of it, not a fork alone and not another project).
function Test-Checkout([string]$Path, [string]$Slug) {
  $remotes = Invoke-Git $Path @('remote', '-v')
  if (-not $remotes) { return $false }
  $pattern = 'github\.com[:/]+' + [regex]::Escape($Slug) + '(\.git)?/?\s'
  foreach ($line in @($remotes)) {
    if ([regex]::IsMatch([string]$line, $pattern, 'IgnoreCase')) { return $true }
  }
  return $false
}

# A branch name against one of the privateBranches patterns: * stands for any
# run of characters (/ included), ? for one, and the rest is taken as it is,
# case counting, as git names branches. Done by hand, not with -like, so the
# desktop app reads the same patterns the same way.
function Test-BranchPattern([string]$Branch, [string]$Pattern) {
  $regex = '^' + ([regex]::Escape($Pattern) -replace '\\\*', '.*' -replace '\\\?', '.') + '$'
  return [regex]::IsMatch($Branch, $regex)
}

# Work its person keeps off the Hub (reporter.json's privateBranches and
# privatePaths): a checkout or worktree on a matching branch, or holding one of
# the paths, a file or a folder, committed or not. Looked up on disk, without
# starting git: the hook asks it at every event.
function Test-Private($Config, [string]$Path, [string]$Branch) {
  if (-not $Config -or -not $Path) { return $false }
  if ($Branch) {
    foreach ($p in @($Config.privateBranches)) {
      if ($p -and (Test-BranchPattern $Branch ([string]$p))) { return $true }
    }
  }
  foreach ($p in @($Config.privatePaths)) {
    if ($p -and (Test-Path -LiteralPath (Join-Path $Path ([string]$p)))) { return $true }
  }
  return $false
}

# The branch a git folder's HEAD names (null when detached), read from the
# file rather than by starting git, for the hook's sake.
function Get-HeadBranch([string]$GitDir) {
  $file = Join-Path $GitDir 'HEAD'
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $null }
  $line = [string](Get-Content -LiteralPath $file -TotalCount 1)
  if ($line -match '^ref:\s*refs/heads/(.+)$') { return $Matches[1].Trim() }
  return $null
}

function Get-Report($Config) {
  # Nothing from a checkout of anything but the Hub's repository.
  $slug = Get-ExpectedRepo $Config
  if (-not (Test-Checkout $Config.repo $slug)) {
    Write-Log "$($Config.repo) has no remote for $slug`: nothing reported"
    return [ordered]@{ machine = $Config.machine; version = $Version; tasks = @(); sessions = @() }
  }
  $tasks = New-Object System.Collections.ArrayList
  $base = 'origin/main'
  if ($Config.base) { $base = $Config.base }
  foreach ($w in (Get-Worktrees $Config.repo)) {
    # A worktree on no branch (a release build, a detached checkout) is not a task.
    if (-not $w.Branch) { continue }
    if (-not (Test-Path -LiteralPath $w.Path)) { continue }
    if (Test-Private $Config $w.Path $w.Branch) { continue }
    [void]$tasks.Add((Get-TaskInfo $w $base))
  }
  $sessions = Get-Sessions
  foreach ($t in $tasks) {
    if ($sessions.ContainsKey($t.name)) { $t.sessions = @($sessions[$t.name]) }
  }
  # Newest activity first, then cut to what the Hub takes.
  $sorted = @($tasks | Sort-Object -Descending -Property {
      $last = ''
      foreach ($k in @('lastChangeAt', 'lastCommitAt', 'agentAt')) {
        if ($_.Contains($k) -and [string]$_[$k] -gt $last) { $last = [string]$_[$k] }
      }
      if ($_.Contains('sessions')) { foreach ($x in $_.sessions) { if ([string]$x.lastAt -gt $last) { $last = [string]$x.lastAt } } }
      $last
    } | Select-Object -First $MaxTasks)
  $main = @()
  $mainPrivate = Test-Private $Config $Config.repo (Get-HeadBranch (Join-Path $Config.repo '.git'))
  if ($sessions.ContainsKey('') -and -not $mainPrivate) { $main = @($sessions['']) }
  return [ordered]@{ machine = $Config.machine; version = $Version; tasks = $sorted; sessions = $main }
}

function Send-Report($Config, $Report) {
  # Also here: a config an older reporter saved may hold an http address.
  Assert-HubAddress $Config.hub
  $json = $Report | ConvertTo-Json -Depth 5 -Compress
  $headers = @{ Authorization = "Bearer $($Config.token)" }
  $uri = $Config.hub.TrimEnd('/') + '/api/work/report'
  $body = [Text.Encoding]::UTF8.GetBytes($json)
  return Invoke-RestMethod -Method Put -Uri $uri -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body -TimeoutSec 20
}

function Get-Error($Err) {
  $msg = $Err.Exception.Message
  if ($Err.ErrorDetails -and $Err.ErrorDetails.Message) { $msg = "$msg $($Err.ErrorDetails.Message)" }
  return $msg
}

# The program the hook and the service start PowerShell with. Homebrew's own
# is started by a launcher that says where its .NET is: the path of the running
# program is the one behind it, which fails without the launcher ("You must
# install or update .NET") and goes with the version number at the next upgrade.
function Get-PwshPath([string]$Running = (Get-Process -Id $PID).Path) {
  if ($Running -match '^(.+)/Cellar/([^/]+)/[^/]+/libexec/pwsh[^/]*$') {
    $launcher = "$($Matches[1])/opt/$($Matches[2])/bin/pwsh"
    if (Test-Path -LiteralPath $launcher) { return $launcher }
  }
  return $Running
}

function Get-HookCommand {
  if ($OnWindows) { return "powershell -NoProfile -ExecutionPolicy Bypass -File `"$Installed`" -Hook" }
  return "`"$(Get-PwshPath)`" -NoProfile -File `"$Installed`" -Hook"
}

function Get-ClaudeSettingsFile {
  $base = $env:CLAUDE_CONFIG_DIR
  if (-not $base) { $base = Join-Path $HOME '.claude' }
  return (Join-Path $base 'settings.json')
}

# Adds the hook to your own Claude Code settings (or, with -Remove, takes it
# out), leaving everything else as it is. A copy of the file is kept first.
function Set-ClaudeHook([switch]$Remove) {
  $file = Get-ClaudeSettingsFile
  $settings = $null
  if (Test-Path -LiteralPath $file) {
    $raw = Get-Content -LiteralPath $file -Raw -Encoding UTF8
    if ($raw -and $raw.Trim()) { $settings = $raw | ConvertFrom-Json }
    Copy-Item -LiteralPath $file -Destination "$file.bak-hub-reporter" -Force
  } else {
    New-Item -ItemType Directory -Force -Path (Split-Path $file -Parent) | Out-Null
  }
  if ($null -eq $settings) { $settings = New-Object PSObject }
  if (-not ($settings.PSObject.Properties.Name -contains 'hooks') -or $null -eq $settings.hooks) {
    $settings | Add-Member -NotePropertyName hooks -NotePropertyValue (New-Object PSObject) -Force
  }
  $command = Get-HookCommand
  foreach ($event in @($HookEvents) + @($PrHookEvent)) {
    $groups = @()
    if ($settings.hooks.PSObject.Properties.Name -contains $event) { $groups = @($settings.hooks.$event) }
    # Ours out (an older path included); everyone else's kept.
    $kept = New-Object System.Collections.ArrayList
    foreach ($group in $groups) {
      $others = @(@($group.hooks) | Where-Object { -not ([string]$_.command -like '*hub-reporter.ps1*') })
      if ($others.Count -eq 0) { continue }
      $group.hooks = $others
      [void]$kept.Add($group)
    }
    if (-not $Remove) {
      if ($event -eq $PrHookEvent) {
        # Only `gh pr …` commands start it, in the background: no other command pays for it.
        $ours = [pscustomobject]@{ type = 'command'; command = $command; timeout = 10; 'if' = 'Bash(gh pr *)'; 'async' = $true }
        [void]$kept.Add([pscustomobject]@{ matcher = 'Bash'; hooks = @($ours) })
      } else {
        $ours = [pscustomobject]@{ type = 'command'; command = $command; timeout = 10 }
        [void]$kept.Add([pscustomobject]@{ hooks = @($ours) })
      }
    }
    if ($kept.Count) {
      $settings.hooks | Add-Member -NotePropertyName $event -NotePropertyValue @($kept) -Force
    } elseif ($settings.hooks.PSObject.Properties.Name -contains $event) {
      $settings.hooks.PSObject.Properties.Remove($event)
    }
  }
  if (@($settings.hooks.PSObject.Properties).Count -eq 0) { $settings.PSObject.Properties.Remove('hooks') }
  $json = $settings | ConvertTo-Json -Depth 64
  [IO.File]::WriteAllText($file, $json, (New-Object Text.UTF8Encoding $false))
  return $file
}

function Confirm-Step([string]$Question, [bool]$Default) {
  if ($Yes) { return $true }
  $hint = if ($Default) { '[Y/n]' } else { '[y/N]' }
  $answer = Read-Host "$Question $hint"
  if (-not $answer) { return $Default }
  return ($answer -match '^[yY]')
}

function Add-ClaudeHook {
  $file = Get-ClaudeSettingsFile
  Write-Host ''
  Write-Host 'Your Claude Code sessions can show under their task on the Hub: working,'
  Write-Host 'waiting for you, or idle. Only the state and times are sent: never a prompt'
  Write-Host "or a transcript. This adds a hook to your own Claude Code settings ($file);"
  Write-Host 'a copy of the file is kept next to it.'
  if (-not (Confirm-Step 'Add it?' $true)) {
    Write-Host 'Skipped. Run this script with -InstallHook to add it later.'
    return
  }
  try {
    $done = Set-ClaudeHook
    Write-Host "Added to $done. New Claude Code sessions report; restart open ones."
  } catch {
    Write-Host "Could not change $file ($($_.Exception.Message)). Nothing was changed."
  }
}

# The launch agent's text: paths are XML-escaped, or an & or < in one breaks the plist.
function Get-LaunchAgentPlist([string]$Pwsh, [string]$Script) {
  $p = [System.Security.SecurityElement]::Escape($Pwsh)
  $s = [System.Security.SecurityElement]::Escape($Script)
  return @"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>org.aurora-hub.reporter</string>
  <key>ProgramArguments</key><array><string>$p</string><string>-NoProfile</string><string>-File</string><string>$s</string><string>-Run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
"@
}

# One ExecStart word: systemd reads \ and " inside quotes and expands % (and,
# in arguments only, $), so a path holding one of them would run something else.
function ConvertTo-SystemdWord([string]$Text, [switch]$Argument) {
  $word = $Text.Replace('\', '\\').Replace('"', '\"').Replace('%', '%%')
  if ($Argument) { $word = $word.Replace('$', '$$') }
  return '"' + $word + '"'
}

# The systemd user unit, apart from installing it so its quoting can be checked on its own.
function Get-SystemdUnit([string]$Pwsh, [string]$Script) {
  return @"
[Unit]
Description=Aurora Hub agent task reporter

[Service]
ExecStart=$(ConvertTo-SystemdWord $Pwsh) -NoProfile -File $(ConvertTo-SystemdWord $Script -Argument) -Run
Restart=always
RestartSec=30

[Install]
WantedBy=default.target
"@
}

function Install-Service {
  if ($OnWindows) {
    $arg = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$Installed`" -Run"
    Stop-WindowsReporter
    try {
      $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $arg
      $trigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
      $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 5)
      Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings `
        -Description 'Sends your Aurora worktrees to the team Hub (Work in progress).' -Force | Out-Null
      Start-ScheduledTask -TaskName $TaskName
      Write-Host "Started, and starts at each logon (Task Scheduler: '$TaskName')."
    } catch {
      # A logon task may need an administrator: the Startup folder needs none.
      $shell = New-Object -ComObject WScript.Shell
      $link = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Startup')) "$TaskName.lnk"))
      $link.TargetPath = 'powershell.exe'
      $link.Arguments = $arg
      $link.WindowStyle = 7
      $link.Save()
      Start-Process powershell.exe -ArgumentList $arg -WindowStyle Hidden
      Write-Host 'Started, and starts at each logon (Startup folder).'
    }
  } elseif ($OnMac) {
    $agents = Join-Path $HOME 'Library/LaunchAgents'
    New-Item -ItemType Directory -Force -Path $agents | Out-Null
    $plist = Join-Path $agents "org.aurora-hub.reporter.plist"
    Get-LaunchAgentPlist (Get-PwshPath) $Installed | Set-Content -Path $plist -Encoding UTF8
    & launchctl unload $plist 2>$null
    & launchctl load $plist
    Write-Host "Started, and starts at each login (launch agent org.aurora-hub.reporter)."
  } else {
    $units = Join-Path $HOME '.config/systemd/user'
    New-Item -ItemType Directory -Force -Path $units | Out-Null
    Get-SystemdUnit (Get-PwshPath) $Installed | Set-Content -Path (Join-Path $units "$ServiceName.service") -Encoding UTF8
    & systemctl --user daemon-reload
    & systemctl --user enable --now "$ServiceName.service"
    & systemctl --user restart "$ServiceName.service"
    Write-Host "Started, and starts with your session (systemctl --user status $ServiceName)."
  }
}

# The reporter started by the task or the Startup folder, and both of those.
function Stop-WindowsReporter {
  if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
  }
  $link = Join-Path ([Environment]::GetFolderPath('Startup')) "$TaskName.lnk"
  if (Test-Path $link) { Remove-Item $link }
  Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -like '*hub-reporter.ps1*-Run*' -and $_.ProcessId -ne $PID } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

function Uninstall-Service {
  if ($OnWindows) {
    Stop-WindowsReporter
  } elseif ($OnMac) {
    $plist = Join-Path $HOME 'Library/LaunchAgents/org.aurora-hub.reporter.plist'
    if (Test-Path $plist) { & launchctl unload $plist 2>$null; Remove-Item $plist }
  } else {
    & systemctl --user disable --now "$ServiceName.service" 2>$null
    $unit = Join-Path $HOME ".config/systemd/user/$ServiceName.service"
    if (Test-Path $unit) { Remove-Item $unit; & systemctl --user daemon-reload }
  }
}

# Where a Claude Code session runs: the folder name of one of the configured
# checkout's worktrees, '' for the checkout itself, or $null elsewhere.
function Find-Place([string]$Cwd, $Config) {
  if (-not $Cwd -or -not $Config) { return $null }
  $repo = [IO.Path]::GetFullPath([string]$Config.repo).TrimEnd('\', '/')
  $repoGit = [IO.Path]::GetFullPath((Join-Path $repo '.git')).TrimEnd('\', '/')
  $dir = $Cwd
  while ($dir) {
    $git = Join-Path $dir '.git'
    if (Test-Path -LiteralPath $git -PathType Leaf) {
      # A worktree: its .git file points into the checkout's .git/worktrees.
      $line = (Get-Content -LiteralPath $git -TotalCount 1) -replace '^gitdir:\s*', ''
      $target = [IO.Path]::GetFullPath($(if ([IO.Path]::IsPathRooted($line)) { $line } else { Join-Path $dir $line }))
      if (-not $target.StartsWith($repoGit, [StringComparison]::OrdinalIgnoreCase)) { return $null }
      # Private work is no place: its sessions are neither kept nor sent.
      if (Test-Private $Config $dir (Get-HeadBranch $target)) { return $null }
      return (Split-Path $dir -Leaf)
    }
    if (Test-Path -LiteralPath $git) {
      $here = [IO.Path]::GetFullPath($dir).TrimEnd('\', '/')
      if (-not $here.Equals($repo, [StringComparison]::OrdinalIgnoreCase)) { return $null }
      if (Test-Private $Config $repo (Get-HeadBranch $repoGit)) { return $null }
      return ''
    }
    $parent = Split-Path $dir -Parent
    if (-not $parent -or $parent -eq $dir) { break }
    $dir = $parent
  }
  return $null
}

# The PR a `gh pr <view|diff|checkout|review|comment…> <number>` command is
# about, in the Hub's repository: by number, #number or its URL. Null for
# another repository (`--repo`), or a command with no number.
function Find-CommandPr([string]$Command, [string]$Slug) {
  $m = [regex]::Match($Command, '\bgh\s+pr\s+(view|diff|checkout|co|review|comment|checks|edit|ready)\b([^;&|\n]*)')
  if (-not $m.Success) { return $null }
  $rest = $m.Groups[2].Value
  $repo = [regex]::Match($rest, '(?:-R|--repo)[\s=]+(\S+)')
  if ($repo.Success -and -not $repo.Groups[1].Value.Trim('"', "'").Equals($Slug, [StringComparison]::OrdinalIgnoreCase)) { return $null }
  $url = [regex]::Match($rest, 'github\.com/([^/\s]+/[^/\s]+)/pull/(\d+)')
  if ($url.Success) {
    if (-not $url.Groups[1].Value.Equals($Slug, [StringComparison]::OrdinalIgnoreCase)) { return $null }
    return [int]$url.Groups[2].Value
  }
  $n = [regex]::Match($rest, '(?:^|\s)#?(\d{1,7})(?=\s|$)')
  if ($n.Success) { return [int]$n.Groups[1].Value }
  return $null
}

# --- Claude Code hook: records the session's state. Fast, no network, never fails.
if ($Hook) {
  try {
    $data = [Console]::In.ReadToEnd() | ConvertFrom-Json
    $event = [string]$data.hook_event_name
    $sid = [string]$data.session_id
    $place = Find-Place ([string]$data.cwd) (Read-Config)
    if ($null -ne $place -and $place -ne '') {
      # The task's "agent active" time.
      New-Item -ItemType Directory -Force -Path $AgentDir | Out-Null
      Set-Content -LiteralPath (Join-Path $AgentDir $place) -Value (Get-Date).ToString('o')
    }
    if ($sid) {
      # A short hash: tells sessions apart without sending their id.
      $sha = [Security.Cryptography.SHA256]::Create()
      $id = (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($sid)) | Select-Object -First 4 | ForEach-Object { $_.ToString('x2') }) -join '')
      $file = Join-Path $SessionDir "$id.json"
      if ($event -eq 'SessionEnd' -or $null -eq $place) {
        Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
      } else {
        $old = $null
        if (Test-Path -LiteralPath $file) { $old = Get-Content -LiteralPath $file -Raw | ConvertFrom-Json }
        $waitingFor = $null
        $keep = $false
        switch ($event) {
          'PostToolUse' { $state = 'working' }
          'UserPromptSubmit' { $state = 'working' }
          'Notification' {
            # Claude Code's notification_type. Its message is read here only, to tell
            # Claude's question from a tool use to approve, and never kept.
            $kind = [string]$data.notification_type
            if ($kind -eq 'permission_prompt') {
              $state = 'waiting'
              # Claude's own question comes as a permission to use its question tool.
              $waitingFor = if (([string]$data.message).TrimEnd().EndsWith('AskUserQuestion')) { 'question' } else { 'permission' }
            } elseif ($kind -in @('elicitation_dialog', 'elicitation_url_dialog')) {
              # An MCP server's form or link to answer: a question too, though not Claude's.
              $state = 'waiting'; $waitingFor = 'question'
            } elseif ($kind -in @('elicitation_complete', 'elicitation_response')) {
              # Answered: the turn goes on.
              $state = 'working'
            } elseif ($kind -eq 'idle_prompt') {
              # A minute after the turn ended, with no answer typed: waiting for a reply,
              # unless a wait is already going on (it keeps its kind and its start).
              if ($old -and [string]$old.state -eq 'waiting') { exit 0 }
              $state = 'waiting'; $waitingFor = 'reply'
            } elseif ($kind -in @('auth_success', 'auth_storage_failure', 'agent_completed', 'plugin_notification') -or $kind.StartsWith('quota_')) {
              # Not a wait (a sign-in, a usage limit, a mod's message…): the record
              # stays as it is, and a wait going on keeps its start.
              exit 0
            } else {
              # An older Claude Code (no type), a background session needing input
              # (agent_needs_input) or a newer type: a wait, as before.
              $state = 'waiting'
            }
          }
          'Stop' { $state = 'idle' }
          'SessionStart' { $state = 'idle' }
          default { $keep = $true }
        }
        if ($keep) {
          $state = if ($old) { [string]$old.state } else { 'idle' }
          if ($old -and $old.waitingFor) { $waitingFor = [string]$old.waitingFor }
        }
        $now = [DateTime]::UtcNow.ToString('o')
        $started = $now
        if ($old -and $old.startedAt) { $started = ConvertTo-Iso (ConvertTo-Utc $old.startedAt) }
        # The PR it works on: from a `gh pr` command, else the one it had.
        $pr = $null
        if ($old -and $old.pr) { $pr = [int]$old.pr }
        if ($event -eq 'PostToolUse') {
          $cfg = Read-Config
          $slug = if ($cfg -and $cfg.githubRepo) { [string]$cfg.githubRepo } else { 'Aurora-Viewer/Aurora-Viewer' }
          $found = Find-CommandPr ([string]$data.tool_input.command) $slug
          if ($found) { $pr = $found }
        }
        New-Item -ItemType Directory -Force -Path $SessionDir | Out-Null
        $record = [ordered]@{
          id = $id; where = $place; state = $state; waitingFor = $waitingFor; startedAt = $started; at = $now; pr = $pr
          # Kept here only: the reporter reads its time, never its content.
          transcript = [string]$data.transcript_path
        }
        [IO.File]::WriteAllText($file, ($record | ConvertTo-Json -Compress), (New-Object Text.UTF8Encoding $false))
      }
    }
  } catch { }
  exit 0
}

if ($Setup) {
  $old = Read-Config
  if (-not $Hub -and $old) { $Hub = $old.hub }
  while (-not $Hub) { $Hub = Read-Host 'Hub address (https://…)' }
  $Hub = $Hub.TrimEnd('/')
  if (-not (Test-HubAddress $Hub)) {
    Write-Host "$Hub is not an https address: the token would cross the network in clear."
    Write-Host 'Give the Hub''s https:// address (plain http only works for this PC: localhost, 127.0.0.1, [::1]). Nothing was changed:'
    Write-Host 'a reporter installed before with an http address still sends to it, until -Setup succeeds or -Uninstall stops it.'
    exit 1
  }

  $defaultRepo = Resolve-Repo (Get-Location).Path
  if (-not $defaultRepo -and $old) { $defaultRepo = $old.repo }
  $repo = $null
  while (-not $repo) {
    $answer = Read-Host "Your Aurora Viewer folder [$defaultRepo]"
    if (-not $answer) { $answer = $defaultRepo }
    if ($answer) { $repo = Resolve-Repo $answer }
    if (-not $repo) { Write-Host 'Not a git checkout. Give the folder of your Aurora Viewer clone.' }
  }

  $defaultMachine = [Environment]::MachineName
  if ($old -and $old.machine) { $defaultMachine = $old.machine }
  $machine = Read-Host "Name for this PC, shown on the Hub [$defaultMachine]"
  if (-not $machine) { $machine = $defaultMachine }

  $secure = Read-Host 'Report token from the Hub (Settings, kind "Report my agent tasks")' -AsSecureString
  $token = (New-Object System.Net.NetworkCredential('', $secure)).Password.Trim()
  if (-not $token -and $old) { $token = $old.token }

  $config = [ordered]@{ hub = $Hub; repo = $repo; machine = $machine; token = $token; base = 'origin/main' }
  # The private work listed by hand stays listed, and off the first report too.
  foreach ($k in @('privateBranches', 'privatePaths')) {
    if ($old -and $old.$k) { $config[$k] = @($old.$k) }
  }
  $slug = Get-ExpectedRepo $config
  if (-not (Test-Checkout $repo $slug)) {
    Write-Host "$repo is not a clone of $slug (none of its remotes is github.com/$slug)."
    Write-Host 'The reporter only reports that repository. Give the folder of your Aurora Viewer clone. Nothing was installed.'
    exit 1
  }
  $config.githubRepo = $slug
  try {
    $result = Send-Report $config (Get-Report $config)
  } catch {
    Write-Host "The Hub refused the report: $(Get-Error $_)"
    $code = 0
    try { $code = [int]$_.Exception.Response.StatusCode } catch { }
    if ($code -eq 401 -or $code -eq 403) {
      Write-Host 'Check that the token is a "report" one (Settings › Agent task reporter › Create a report token).'
    } elseif ($code -eq 0 -or $code -eq 404) {
      Write-Host 'Check the Hub address.'
    }
    Write-Host 'Nothing was installed.'
    exit 1
  }
  Save-Config $config
  if ($PSCommandPath -ne $Installed) { Copy-Item -LiteralPath $PSCommandPath -Destination $Installed -Force }
  Write-Host "Reported $($result.tasks) task(s) from $machine."
  Install-Service
  Add-ClaudeHook
  exit 0
}

if ($InstallHook -or $UninstallHook) {
  if (-not (Test-Path -LiteralPath $Installed)) {
    Write-Host 'Set the reporter up first: run this script with -Setup -Hub <address>.'
    exit 1
  }
  if ($InstallHook) { Add-ClaudeHook; exit 0 }
  $done = Set-ClaudeHook -Remove
  Write-Host "Removed from $done."
  exit 0
}

if ($Uninstall) {
  Uninstall-Service
  Write-Host 'Stopped and removed from your session.'
  try {
    $file = Get-ClaudeSettingsFile
    if ((Test-Path -LiteralPath $file) -and ((Get-Content -LiteralPath $file -Raw) -like '*hub-reporter.ps1*')) {
      $null = Set-ClaudeHook -Remove
      Write-Host "Hook removed from $file."
    }
  } catch { Write-Host "Could not remove the hook from your Claude Code settings: $($_.Exception.Message)" }
  if (Confirm-Step "Delete the saved settings and token too ($Dir)?" $false) {
    Remove-Item -Recurse -Force $Dir
    Write-Host 'Deleted.'
  }
  Write-Host 'Revoke the token on the Hub (Settings) if you no longer use it.'
  exit 0
}

$config = Read-Config
if (-not $config) {
  Write-Host "Not set up yet: run this script with -Setup -Hub <address>."
  exit 1
}

if ($Status) {
  $masked = if ($config.token) { $config.token.Substring(0, [Math]::Min(8, $config.token.Length)) + '…' } else { '(none)' }
  $refused = if (Test-HubAddress $config.hub) { '' } else { ' (not https: this version sends nothing, but a reporter installed before it still does; run -Setup again with the https address)' }
  Write-Host "Hub:     $($config.hub)$refused"
  Write-Host "Aurora:  $($config.repo)"
  $slug = Get-ExpectedRepo $config
  $match = if (Test-Checkout $config.repo $slug) { 'yes' } else { 'NO: nothing is reported' }
  Write-Host "Follows: $slug (this checkout is a clone of it: $match)"
  Write-Host "PC name: $($config.machine)"
  Write-Host "Token:   $masked"
  if (Test-Path $LogFile) { Write-Host "Last log lines ($LogFile):"; Get-Content $LogFile -Tail 3 | ForEach-Object { Write-Host "  $_" } }
  Write-Host ''
  Write-Host 'What it sends:'
  Get-Report $config | ConvertTo-Json -Depth 5
  exit 0
}

if ($Once) {
  $result = Send-Report $config (Get-Report $config)
  Write-Host "Reported $($result.tasks) task(s)."
  exit 0
}

if ($Run) {
  Write-Log "reporter $Version started for $($config.machine)"
  $failing = $false
  while ($true) {
    try {
      # Read again each time: a new token or folder applies without a restart.
      $config = Read-Config
      $null = Send-Report $config (Get-Report $config)
      if ($failing) { Write-Log 'reporting again'; $failing = $false }
    } catch {
      if (-not $failing) { Write-Log "report failed: $(Get-Error $_)" }
      $failing = $true
    }
    Start-Sleep -Seconds 60
  }
}

Get-Help $PSCommandPath
