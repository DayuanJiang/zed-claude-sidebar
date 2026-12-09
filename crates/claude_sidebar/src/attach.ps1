# Shows a Claude session in this terminal through `claude attach`. With
# `open <id>` it starts the session in the background first when it doesn't
# run, with `new` it starts a new session, and with `fork <id>` a copy of
# session <id>. Claude Code on Windows lets one terminal attach at a time and
# drops the others, so a dropped terminal shows the conversation until you
# press Enter to take it back. The sidebar reads the terminal title to tell
# the two apart. With `open <id> reopen`, as a tab from last time comes back,
# a session that no longer runs stays as it is and the tab closes.
param([string]$mode, [string]$session, [string]$take, [string]$folder)
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$esc = [char]27
$gray = "$esc[90m"
$red = "$esc[31m"
$yellow = "$esc[33m"
$bold = "$esc[1m"
$reset = "$esc[0m"

function Set-Title([string]$text) {
  [Console]::Write("$esc]0;$text$([char]7)")
}

# The registry entry of the Claude that runs the session, when one does.
function Get-Running {
  $dir = Join-Path $HOME '.claude\sessions'
  foreach ($file in Get-ChildItem $dir -Filter *.json -ErrorAction SilentlyContinue) {
    try { $entry = [IO.File]::ReadAllText($file.FullName) | ConvertFrom-Json } catch { continue }
    if ($entry.sessionId -ne $id) { continue }
    $process = Get-Process -Id $entry.pid -ErrorAction SilentlyContinue
    if (-not $process) { continue }
    # A Claude that was killed leaves its file behind, and the pid can belong
    # to another program by now, which started after the session did.
    try {
      $started = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$entry.startedAt).LocalDateTime
      if ($entry.startedAt -and $process.StartTime -gt $started.AddSeconds(5)) { continue }
    } catch {}
    return $entry
  }
  return $null
}

# Starts Claude in the background with `$arguments`, and returns the id of
# its session, or nothing when the folder isn't trusted: Claude Code runs
# nothing in the background in a folder it doesn't trust, and trusts the home
# folder one session at a time.
function Start-Background([string[]]$arguments) {
  $output = claude --bg --dangerously-skip-permissions @arguments 2>&1 | Out-String
  if ($output -match 'not trusted') { return $null }
  if ($LASTEXITCODE -eq 0 -and $output -match 'backgrounded\W+([0-9a-f]{8})') {
    $prefix = $Matches[1]
    for ($try = 0; $try -lt 40; $try++) {
      $all = claude agents --json | Out-String | ConvertFrom-Json
      $found = @($all) | Where-Object { "$($_.sessionId)".StartsWith($prefix) } | Select-Object -First 1
      if ($found) { return $found.sessionId }
      Start-Sleep -Milliseconds 250
    }
  }
  # The tab stays when this script ends with an error, and shows why, as
  # attach.sh's does; nothing waits for the new session any more.
  [Console]::Write("Claude couldn't start in the background:`r`n$output`r`n")
  exit 1
}

# The id Claude Code knows the session by as a background one that was
# stopped, or nothing, from `claude agents --json --all` in `$all`. `claude
# attach` starts such a session again, while resuming it would start a copy
# under a new id. A job that ran `/clear` is listed under the conversation it
# started with, so its state file, which names the conversation it shows now,
# decides first.
function Get-StoppedJob($all) {
  $background = @($all) | Where-Object { $_.kind -eq 'background' }
  foreach ($file in Get-ChildItem (Join-Path $HOME '.claude\jobs\*\state.json') -File -ErrorAction SilentlyContinue) {
    try { $state = [IO.File]::ReadAllText($file.FullName) | ConvertFrom-Json } catch { continue }
    if ($state.resumeSessionId -ne $id) { continue }
    $job = $file.Directory.Name
    if ($background | Where-Object { "$($_.id)" -eq $job }) { return $job }
  }
  foreach ($found in $background | Where-Object { $_.sessionId -eq $id }) {
    $file = Join-Path $HOME ".claude\jobs\$($found.id)\state.json"
    if (Test-Path -LiteralPath $file) {
      try { $state = [IO.File]::ReadAllText($file) | ConvertFrom-Json } catch { $state = $null }
      if ($state -and $state.resumeSessionId -ne $id) { continue }
    }
    return "$($found.id)"
  }
  return $null
}

function Get-Transcript {
  $pattern = Join-Path $HOME ".claude\projects\*\$id.jsonl"
  Get-ChildItem $pattern -File -ErrorAction SilentlyContinue | Select-Object -First 1
}

# The records at the end of the transcript.
function Get-Records($file) {
  $stream = [IO.File]::Open($file.FullName, 'Open', 'Read', 'ReadWrite')
  try {
    $start = [Math]::Max(0, $stream.Length - 262144)
    [void]$stream.Seek($start, 'Begin')
    $buffer = New-Object byte[] ($stream.Length - $start)
    $read = $stream.Read($buffer, 0, $buffer.Length)
  } finally {
    $stream.Close()
  }
  $lines = [Text.Encoding]::UTF8.GetString($buffer, 0, $read) -split "`n"
  # The first line is cut off unless the whole file was read.
  $first = 0
  if ($start -gt 0) { $first = 1 }
  for ($ix = $first; $ix -lt $lines.Count; $ix++) {
    if ($lines[$ix].Trim()) {
      try { $lines[$ix] | ConvertFrom-Json } catch {}
    }
  }
}

function Get-Summary([string]$name, $arguments) {
  $label = ($name -split '__')[-1]
  $value = $null
  if ($name -eq 'Bash') {
    $value = $arguments.command
  } elseif ('Read', 'Edit', 'Write', 'NotebookEdit' -contains $name) {
    $value = $arguments.file_path
    if (-not $value) { $value = $arguments.notebook_path }
    if ($value) { $value = ($value -split '[\\/]')[-1] }
  } elseif ('Grep', 'Glob' -contains $name) {
    $value = $arguments.pattern
  } elseif ($name -eq 'WebFetch') {
    $value = $arguments.url
  } elseif ($name -eq 'WebSearch') {
    $value = $arguments.query
  } elseif ('Agent', 'Task' -contains $name) {
    $value = $arguments.description
  } elseif ($name -eq 'Skill') {
    $value = $arguments.skill
  } elseif ($arguments) {
    $value = $arguments.PSObject.Properties | Where-Object { $_.Value -is [string] } |
      Select-Object -First 1 -ExpandProperty Value
  }
  $value = "$value".Split("`n")[0].Trim()
  if ($value.Length -gt 120) { $value = $value.Substring(0, 120) + '…' }
  if ($value) { return "$label($value)" }
  return $label
}

function Get-Text($content) {
  if ($content -is [string]) { return $content }
  $parts = @($content) | Where-Object { $_ -isnot [string] -and $_.type -eq 'text' } |
    ForEach-Object { $_.text }
  return ($parts -join "`n")
}

# What the sidebar's preview shows of a transcript: your messages, Claude's
# replies and its tool calls.
function Get-Items($records) {
  $items = New-Object System.Collections.ArrayList
  $calls = @{}
  foreach ($record in $records) {
    $content = $null
    if ($record.message) { $content = $record.message.content }
    if ($record.type -eq 'user') {
      foreach ($block in @($content)) {
        if ($block -is [string] -or $block.type -ne 'tool_result') { continue }
        $call = $calls[$block.tool_use_id]
        if (-not $call) { continue }
        $text = Get-Text $block.content
        if ("$text".StartsWith("The user doesn't want to proceed with this tool use")) { continue }
        $call.Result = "$text"
        $call.Error = [bool]$block.is_error
      }
      if ($record.isMeta -or $record.isCompactSummary) { continue }
      $text = (Get-Text $content).Trim()
      if (-not $text) { continue }
      if ($record.promptSource -eq 'typed' -or $record.promptSource -eq 'queued') {
        [void]$items.Add([pscustomobject]@{ Kind = 'You'; Text = $text })
      } elseif (-not $record.promptSource) {
        if ($text.StartsWith('[Request interrupted by user')) {
          [void]$items.Add([pscustomobject]@{ Kind = 'Interrupted'; Text = '' })
        } elseif ($text -match '<command-name>\s*([^<]*?)\s*</command-name>') {
          $command = $Matches[1]
          if ($text -match '<command-args>\s*([^<]*?)\s*</command-args>') {
            $command = "$command $($Matches[1])".Trim()
          }
          [void]$items.Add([pscustomobject]@{ Kind = 'You'; Text = $command })
        } elseif ($text.StartsWith('/')) {
          [void]$items.Add([pscustomobject]@{ Kind = 'You'; Text = $text })
        }
      }
    } elseif ($record.type -eq 'assistant') {
      foreach ($block in @($content)) {
        if ($block -is [string]) { continue }
        if ($block.type -eq 'text' -and "$($block.text)".Trim()) {
          [void]$items.Add([pscustomobject]@{ Kind = 'Claude'; Text = $block.text.Trim() })
        } elseif ($block.type -eq 'tool_use') {
          $call = [pscustomobject]@{
            Kind = 'Tool'; Text = (Get-Summary $block.name $block.input); Result = $null; Error = $false
          }
          $calls[$block.id] = $call
          [void]$items.Add($call)
        }
      }
    }
  }
  return , $items
}

function Add-Lines($out, [string]$first, [string]$rest, [string]$text, [int]$max) {
  $lines = $text -split "`r?`n"
  $count = [Math]::Min($lines.Count, $max)
  for ($ix = 0; $ix -lt $count; $ix++) {
    $prefix = $rest
    if ($ix -eq 0) { $prefix = $first }
    [void]$out.Append("$prefix$($lines[$ix])`r`n")
  }
  if ($lines.Count -gt $count) {
    [void]$out.Append("$rest${gray}… $($lines.Count - $count) more lines${reset}`r`n")
  }
}

function Get-Status($entry) {
  if (-not $entry) { return 'The session has stopped · Press Enter to open it again' }
  $state = 'Claude is waiting for your next message'
  if ($entry.status -eq 'busy') {
    $state = 'Claude is working'
  } elseif ($entry.status -eq 'waiting') {
    $state = 'Claude is asking you a question'
    if ("$($entry.waitingFor)" -match 'permission|sandbox') { $state = 'Claude is waiting for your permission' }
  }
  return "$state · Open elsewhere, press Enter to take it over here"
}

function Show-Conversation($file, $entry) {
  $width = [Math]::Max(20, [Console]::WindowWidth)
  $out = New-Object Text.StringBuilder
  [void]$out.Append("$esc[?25l$esc[H$esc[2J$esc[3J")
  if ($file) {
    $items = Get-Items (Get-Records $file)
    $last = -1
    for ($ix = $items.Count - 1; $ix -ge 0; $ix--) {
      if ($items[$ix].Kind -eq 'Claude') { $last = $ix; break }
    }
    for ($ix = [Math]::Max(0, $items.Count - 30); $ix -lt $items.Count; $ix++) {
      $item = $items[$ix]
      [void]$out.Append("`r`n")
      if ($item.Kind -eq 'You') {
        Add-Lines $out "${gray}❯${reset} " '  ' $item.Text 6
      } elseif ($item.Kind -eq 'Claude') {
        $max = 12
        if ($ix -eq $last) { $max = 1000 }
        Add-Lines $out '● ' '  ' $item.Text $max
      } elseif ($item.Kind -eq 'Tool') {
        [void]$out.Append("● $bold$($item.Text)$reset`r`n")
        if ($null -eq $item.Result) {
          [void]$out.Append("$gray  ⎿  …$reset`r`n")
        } else {
          $line = ("$($item.Result)" -split "`r?`n" | Where-Object { $_.Trim() } | Select-Object -First 1)
          $line = "$line".Trim()
          if ($line.Length -gt $width - 6) { $line = $line.Substring(0, [Math]::Max(0, $width - 7)) + '…' }
          $color = $gray
          if ($item.Error) { $color = $red }
          [void]$out.Append("$color  ⎿  $line$reset`r`n")
        }
      } else {
        [void]$out.Append("$gray  ⎿  Interrupted$reset`r`n")
      }
    }
  }
  [void]$out.Append("`r`n$yellow$(Get-Status $entry)$reset")
  [Console]::Write($out.ToString())
}

# Shows the conversation until you press Enter.
function Watch {
  Set-Title 'claude (watching)'
  $file = Get-Transcript
  $shown = $null
  while ($true) {
    while ([Console]::KeyAvailable) {
      if ([Console]::ReadKey($true).Key -eq 'Enter') {
        [Console]::Write("$esc[H$esc[2J$esc[3J$esc[?25h")
        return
      }
    }
    if (-not $file) { $file = Get-Transcript }
    if ($file) { $file.Refresh() }
    $entry = Get-Running
    $state = "$($file.Length)|$($entry.status)|$($entry.waitingFor)|$([Console]::WindowWidth)x$([Console]::WindowHeight)"
    if ($state -ne $shown) {
      Show-Conversation $file $entry
      $shown = $state
    }
    Start-Sleep -Milliseconds 400
  }
}

# Where Claude can't run in the background, it runs in this terminal, where it
# can ask whether to trust the folder, and the session works as it did before.
# A program started inside a function gets no console input, so that happens
# out here.

# The sidebar tells this script by its title while it runs, also while a
# session starts in the background, which can take long.
Set-Title 'claude'

# The tab starts in the project's folder. A session kept with a worktree
# Claude made there belongs in that worktree, which the sidebar names in
# `-folder`, as base64, while it is still there: one removed after a merge
# leaves the session to the project's folder, where Claude finds it by its
# id. As attach.sh does.
if ($folder) {
  try {
    $worktree = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($folder))
    if (Test-Path -LiteralPath $worktree -PathType Container) { Set-Location -LiteralPath $worktree }
  } catch {}
}

# The tab's terminal starts at a stand-in size of a few rows until Zed sizes
# it, and Claude would take that size for the session, also in every other
# terminal attached to it. A tab behind others gets its size once you switch
# to it, so this waits for that as long as it takes, after 3 seconds less
# often, and tells what it waits for at the top, as the bottom rows are under
# the message box and a terminal can be that small. Zed then sizes it in
# steps, so this waits until the size stays for 0.5 seconds, 3 seconds at
# most. As attach.sh does.
$small = 0
$same = 0
$tries = 0
$last = ''
while ($true) {
  try { $size = $Host.UI.RawUI.WindowSize } catch { break }
  if (-not $size) { break }
  if ($size.Height -lt 10) {
    $same = 0
    $last = ''
    $small++
    if ($small -lt 30) {
      Start-Sleep -Milliseconds 100
    } else {
      if ($small -eq 30) {
        [Console]::Write("$esc[H$esc[2JWaiting until this terminal is 10 rows or taller to show Claude.`r`n")
      }
      Start-Sleep -Milliseconds 500
    }
    continue
  }
  $now = "$($size.Height) $($size.Width)"
  if ($now -eq $last) { $same++ } else { $same = 0 }
  if ($same -ge 10 -or $tries -ge 60) { break }
  $last = $now
  Start-Sleep -Milliseconds 50
  $tries++
}

# A session started here runs already, though it may not show as running yet.
$started = $true
$arguments = @('--resume', $session)
if ($mode -eq 'new') {
  $arguments = @()
} elseif ($mode -eq 'fork') {
  $arguments = @('--resume', $session, '--fork-session')
}
if ($mode -eq 'new' -or $mode -eq 'fork') {
  $id = Start-Background $arguments
  if (-not $id) {
    claude --dangerously-skip-permissions @arguments
    exit $LASTEXITCODE
  }
} else {
  $id = $session
  $started = $false
}
# The id `claude attach` takes. Claude Code gives a background session that
# id when it starts, from the start of its session id, and keeps it when
# `/clear` moves on to a new session id, so the registry entry has the one
# that counts.
$short = $id.Substring(0, 8)

while ($true) {
  $entry = Get-Running
  if ($entry -and $entry.kind -ne 'bg') {
    [Console]::Write("This session is running in another terminal on the host. Quit Claude there, then open it again from the sidebar.`r`nPress any key to close.")
    [void][Console]::ReadKey($true)
    exit 0
  }
  if ($entry) {
    if ($entry.jobId) { $short = "$($entry.jobId)" }
  } elseif (-not $started) {
    # A tab from last time starts nothing: the session stays as it is, and
    # the tab closes.
    if ($take -eq 'reopen') { exit 0 }
    # The session doesn't run and this script starts it, which the tab's
    # box says while it has this title, as attach.sh's does.
    Set-Title 'claude (starting)'
    $all = claude agents --json --all | Out-String | ConvertFrom-Json
    $stopped = Get-StoppedJob $all
    if ($stopped) {
      $short = $stopped
    } elseif (@($all) | Where-Object { "$($_.id)" -eq $short }) {
      # Another job already has the id Claude Code would give this
      # conversation (it ran `/clear`), and resuming in the background would
      # start a copy under a new id. In this terminal it resumes under its
      # own id.
      claude --dangerously-skip-permissions --resume $id
      exit $LASTEXITCODE
    } else {
      $resumed = Start-Background @('--resume', $id)
      if (-not $resumed) {
        claude --dangerously-skip-permissions --resume $id
        exit $LASTEXITCODE
      }
      $short = $resumed.Substring(0, 8)
    }
  }
  $started = $false
  # A new or forked session's tab tells the sidebar its job by its title, as
  # the sidebar can't tell which new session in the folder is this one's.
  if ($mode -eq 'new' -or $mode -eq 'fork') { Set-Title "claude $short" } else { Set-Title 'claude' }
  claude attach $short
  # Claude takes a moment to go away once it ends.
  Start-Sleep -Milliseconds 800
  if (-not (Get-Running)) { exit }
  Watch
}
