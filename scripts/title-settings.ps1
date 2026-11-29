# title-settings.ps1 - read or change the title's own settings file (the game's settings.xml, which the
# title reads at start and writes back). Used by scripts\play-tapin.ps1; safe to run by hand while the game is closed.
#
#   powershell -File scripts\title-settings.ps1                     show the output size and upscaler quality, plus the knobs
#   powershell -File scripts\title-settings.ps1 -Width 1920 -Height 1080
#   powershell -File scripts\title-settings.ps1 -FsrQuality 3
#   powershell -File scripts\title-settings.ps1 -Restore            put back the copy saved before the first change
#
# Any setting, by its name in settings.xml (the file is written by the title on its first run):
#   -Set lodScale=0.7,smallCullThreshold=3        change values (one comma list; empty items are ignored)
#   -Set rtDynamicShadows=false,uiResolution.width=1920,uiResolution.height=1080
#   -Get lodScale,grassLod                        print values
#   -Check lodScale=0.7,rtDynamicShadows=false    after a run: did the edit survive? (exit 2 if any value differs)
#   -RestoreSet                                   put back settings.xml.before-set (the state before -Set)
#   -Path <file>                                  work on another settings.xml (for tests)
#   -WhereIs                                      print the settings.xml the layer would use, and nothing else
#
# Which settings.xml: the one under the data folder the layer itself uses, found the same way
# (crates\victory-core\src\config.rs): VICTORY_DATA_DIR if set and not empty; else [paths] data_dir in the config
# file (VICTORY_CONFIG if set and not empty, else victory.toml at the repository root, where play-tapin.ps1 runs
# the layer); else %LOCALAPPDATA%\victory\data. Relative paths are taken from the repository root (-Root), as the
# layer takes them from the folder it runs in. A VICTORY_CONFIG that does not exist, or a data_dir this script
# cannot read, is an error (exit 1) and changes nothing. No settings.xml there yet: exit 3, nothing changed.
# Exit codes: 0 done; 1 error, nothing changed; 2 -Check found a value not held; 3 no settings.xml yet.
#
# Names: an element's last name when it is unique (lodScale), otherwise enough of its path to be unique
# (uiResolution.width, resolutionFullscreen.width, graphics.versionMajor). The value is the element's value
# attribute, or its text (videoCardDescription); name@attr reaches any other attribute. Values must fit the
# current one: true/false stays a bool, an integer an integer; decimals are written in the file's own form
# (0.7 -> 0.700000). An unknown or ambiguous name changes nothing and lists the close matches.
#
# Backups: the first change saves settings.xml.orig (never overwritten); -Restore copies it back. -Set also saves
# settings.xml.before-set, the file as it was before that call; -RestoreSet copies it back and removes it. If an
# earlier -Set was never restored, its .before-set is kept (it still holds the state before any -Set).
# Edits are text replacements on the bytes as read (encoding, BOM and line endings kept).
# The title sized its output at 3840x2160 from this file and rendered at 2560x1440 (fsrQuality 2, upscaled).
# In Series S mode the title rewrote the advanced block to its own preset, so check edits with -Check after a run.
param([int]$Width, [int]$Height, [int]$FsrQuality = -1, [switch]$Restore,
      [string[]]$Set, [string[]]$Get, [string[]]$Check, [switch]$RestoreSet, [string]$Path,
      [switch]$WhereIs, [string]$Root)

if (-not $Root) { $Root = Split-Path $PSScriptRoot -Parent }
# A path as the layer, run from $Root, reads it.
function Get-FromRoot([string]$p) { if ([IO.Path]::IsPathRooted($p)) { return $p } return (Join-Path $Root $p) }
# A TOML string value: 'literal' or "basic" (with its escapes); $null if it is neither.
function ConvertFrom-TomlString([string]$v) {
    if ($v -match "^'([^']*)'\s*(#.*)?$") { return $Matches[1] }
    if ($v -match '^"((?:[^"\\]|\\.)*)"\s*(#.*)?$') {
        $s = $Matches[1]
        $simple = New-Object 'System.Collections.Generic.Dictionary[string,string]'
        $simple['b'] = [string][char]8; $simple['t'] = "`t"; $simple['n'] = "`n"; $simple['f'] = [string][char]12
        $simple['r'] = "`r"; $simple['"'] = '"'; $simple['\'] = '\'
        return [regex]::Replace($s, '\\(u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|.)', {
            param($m)
            $c = $m.Groups[1].Value
            if ($c.Length -gt 1) { return [char]::ConvertFromUtf32([Convert]::ToInt32($c.Substring(1), 16)) }
            if ($simple.ContainsKey($c)) { return $simple[$c] }
            throw "unknown escape \$c"
        })
    }
    return $null
}
# [paths] data_dir (or paths.data_dir) of a config file: @{ Value } (Value $null: not there), or an error string.
function Get-TomlDataDir([string]$toml) {
    $section = ''
    foreach ($raw in [IO.File]::ReadAllLines($toml)) {
        $line = $raw.Trim()
        if ($line -eq '' -or $line.StartsWith('#')) { continue }
        if ($line -match '^\[\[?\s*([^\]]*?)\s*\]\]?\s*(#.*)?$') { $section = ($Matches[1] -replace '["''\s]', ''); continue }
        $eq = $line.IndexOf('=')
        if ($eq -lt 1) { continue }
        $key = ($line.Substring(0, $eq) -replace '["''\s]', '')
        $full = if ($section) { "$section.$key" } else { $key }
        if ($full -ne 'paths.data_dir') { continue }
        $value = $line.Substring($eq + 1).Trim()
        try { $s = ConvertFrom-TomlString $value } catch { return "$toml`: data_dir: $($_.Exception.Message)" }
        if ($null -eq $s) { return "$toml`: data_dir is not a one-line TOML string: $value" }
        return @{ Value = $s }
    }
    return @{ Value = $null }
}
# The data folder the layer uses, and where it came from; an error string if it cannot be known.
function Resolve-DataDir {
    if ($env:VICTORY_DATA_DIR) { return @{ Dir = (Get-FromRoot $env:VICTORY_DATA_DIR); From = 'VICTORY_DATA_DIR' } }
    $toml = if ($env:VICTORY_CONFIG) { Get-FromRoot $env:VICTORY_CONFIG } else { Join-Path $Root 'victory.toml' }
    if (Test-Path -LiteralPath $toml -PathType Leaf) {
        $found = Get-TomlDataDir $toml
        if ($found -is [string]) { return $found }
        if ($found.Value) { return @{ Dir = (Get-FromRoot $found.Value); From = "data_dir in $toml" } }
    } elseif ($env:VICTORY_CONFIG) {
        return "VICTORY_CONFIG points at $toml, which does not exist (the layer would not start)"
    }
    $base = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } elseif ($env:XDG_CACHE_HOME) { $env:XDG_CACHE_HOME }
            elseif ($env:HOME) { Join-Path $env:HOME '.cache' } else { $null }
    if (-not $base) { return 'cannot determine a user folder; set VICTORY_DATA_DIR' }
    return @{ Dir = (Join-Path (Join-Path $base 'victory') 'data'); From = 'the default' }
}

if ($Path) { $file = $Path; $from = '-Path' } else {
    $data = Resolve-DataDir
    if ($data -is [string]) { Write-Host "error: $data; nothing changed."; exit 1 }
    $file = Join-Path $data.Dir '7952987A\storage\settings\settings.xml'
    $from = $data.From
}
if ($WhereIs) { Write-Output $file; exit 0 }
$orig = "$file.orig"
$beforeSet = "$file.before-set"
if (-not (Test-Path -LiteralPath $file)) { Write-Host "No title settings yet at $file (data folder from $from; the title writes it on its first run)."; exit 3 }

if ($Restore) {
    if (Test-Path $orig) {
        try { Copy-Item -LiteralPath $orig -Destination $file -Force -ErrorAction Stop }
        catch { Write-Host "error: restoring $file from $orig failed: $($_.Exception.Message)"; exit 1 }
        Write-Host "Restored $file from $orig"
    } else { Write-Host 'Nothing to restore (no .orig saved).' }
    exit 0
}
if ($RestoreSet) {
    if (Test-Path $beforeSet) {
        try { Copy-Item -LiteralPath $beforeSet -Destination $file -Force -ErrorAction Stop }
        catch { Write-Host "error: restoring $file from $beforeSet failed (backup kept): $($_.Exception.Message)"; exit 1 }
        Remove-Item -LiteralPath $beforeSet -Force
        Write-Host "Restored $file from $beforeSet (removed the backup)"
    } else { Write-Host 'Nothing to restore (no .before-set saved).' }
    exit 0
}

# ---- read: keep the encoding and BOM so a write with no change gives the same bytes ----
$bytes = [IO.File]::ReadAllBytes($file)
$bomLen = 0
if ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) {
    $enc = New-Object System.Text.UTF8Encoding($false, $true); $bomLen = 3
} elseif ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFF -and $bytes[1] -eq 0xFE) {
    $enc = New-Object System.Text.UnicodeEncoding($false, $false, $true); $bomLen = 2
} elseif ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFE -and $bytes[1] -eq 0xFF) {
    $enc = New-Object System.Text.UnicodeEncoding($true, $false, $true); $bomLen = 2
} else {
    $enc = New-Object System.Text.UTF8Encoding($false, $true)
}
try { $text = $enc.GetString($bytes, $bomLen, $bytes.Length - $bomLen) }
catch { Write-Host "error: $file is not valid text in its encoding; nothing changed."; exit 1 }

# ---- index every settable value: path (without the root element), kind, span in $text ----
$tagRx = New-Object System.Text.RegularExpressions.Regex('<!--.*?-->|<\?.*?\?>|<!\[CDATA\[.*?\]\]>|<!DOCTYPE[^>]*>|<(/?)([A-Za-z_][\w.:\-]*)((?:\s+[\w.:\-]+\s*=\s*(?:"[^"]*"|''[^'']*''))*)\s*(/?)>',
    [System.Text.RegularExpressions.RegexOptions]::Singleline)
$attrRx = New-Object System.Text.RegularExpressions.Regex('([\w.:\-]+)\s*=\s*(?:"([^"]*)"|''([^'']*)'')')
$entries = New-Object System.Collections.ArrayList
$stack = New-Object System.Collections.ArrayList   # each: @{ Name; ContentStart; HasChildren }
function Get-ElemPath([string]$leaf) {
    $names = @(); for ($i = 1; $i -lt $stack.Count; $i++) { $names += $stack[$i].Name }
    if ($stack.Count -ge 1) { $names += $leaf; return ($names -join '.') }
    return $null   # the root element itself
}
function Add-Entry($p, $kind, $start, $len) {
    [void]$entries.Add([pscustomobject]@{ Path = $p; Kind = $kind; Start = $start; Length = $len; Raw = $text.Substring($start, $len) })
}
foreach ($m in $tagRx.Matches($text)) {
    if (-not $m.Groups[2].Success) { continue }   # comment, declaration, CDATA
    $name = $m.Groups[2].Value
    if ($m.Groups[1].Value -eq '/') {
        if ($stack.Count -eq 0) { break }
        $top = $stack[$stack.Count - 1]; $stack.RemoveAt($stack.Count - 1)
        if (-not $top.HasChildren -and $stack.Count -ge 1) {
            $p = Get-ElemPath $top.Name
            Add-Entry $p 'text' $top.ContentStart ($m.Index - $top.ContentStart)
        }
        continue
    }
    if ($stack.Count -gt 0) { $stack[$stack.Count - 1].HasChildren = $true }
    $p = Get-ElemPath $name
    if ($p) {
        $attrStart = $m.Groups[3].Index
        foreach ($a in $attrRx.Matches($m.Groups[3].Value)) {
            $g = if ($a.Groups[2].Success) { $a.Groups[2] } else { $a.Groups[3] }
            $an = $a.Groups[1].Value
            Add-Entry "$p@$an" 'attr' ($attrStart + $g.Index) $g.Length
            if ($an -eq 'value') { Add-Entry $p 'attr' ($attrStart + $g.Index) $g.Length }
        }
    }
    if ($m.Groups[4].Value -ne '/') { [void]$stack.Add(@{ Name = $name; ContentStart = $m.Index + $m.Length; HasChildren = $false }) }
}

function Get-Distance([string]$a, [string]$b) {
    $a = $a.ToLowerInvariant(); $b = $b.ToLowerInvariant()
    $prev = 0..$b.Length
    for ($i = 1; $i -le $a.Length; $i++) {
        $cur = @($i) + (1..$b.Length | ForEach-Object { 0 })
        for ($j = 1; $j -le $b.Length; $j++) {
            $cost = if ($a[$i - 1] -eq $b[$j - 1]) { 0 } else { 1 }
            $cur[$j] = [Math]::Min([Math]::Min($cur[$j - 1] + 1, $prev[$j] + 1), $prev[$j - 1] + $cost)
        }
        $prev = $cur
    }
    return $prev[$b.Length]
}
function Get-Close([string]$key) {
    $k = $key.ToLowerInvariant()
    $leafKey = ($k -split '[.@]')[-1]
    $hits = @()
    foreach ($e in $entries) {
        if ($e.Path -match '@value$') { continue }
        $leaf = (($e.Path -split '\.')[-1]).ToLowerInvariant()
        if ($leaf.Contains($leafKey) -or $leafKey.Contains($leaf) -or (Get-Distance $leaf $leafKey) -le 3) { $hits += $e.Path }
    }
    return @($hits | Select-Object -Unique | Select-Object -First 10)
}
# Returns the entry, or a string with the error.
function Find-Entry([string]$key) {
    foreach ($ci in $false, $true) {
        $found = @($entries | Where-Object {
            if ($ci) { $_.Path -ieq $key -or $_.Path.EndsWith(".$key", [StringComparison]::OrdinalIgnoreCase) }
            else { $_.Path -ceq $key -or $_.Path.EndsWith(".$key", [StringComparison]::Ordinal) } })
        # name and name@value are the same span; keep one
        $found = @($found | Where-Object { -not ($_.Path -match '@value$' -and $key -notmatch '@') })
        if ($found.Count -eq 1) { return $found[0] }
        # a full path beats longer paths that end with it (versionMajor = the root's own)
        $exact = @($found | Where-Object { if ($ci) { $_.Path -ieq $key } else { $_.Path -ceq $key } })
        if ($exact.Count -eq 1) { return $exact[0] }
        if ($found.Count -gt 1) { return "'$key' is ambiguous: " + (($found | ForEach-Object { $_.Path }) -join ', ') }
    }
    $close = Get-Close $key
    if ($close.Count -gt 0) { return "unknown setting '$key'; close matches: " + ($close -join ', ') }
    return "unknown setting '$key' (no close matches)"
}
function ConvertFrom-Xml([string]$s) { return $s.Replace('&lt;', '<').Replace('&gt;', '>').Replace('&quot;', '"').Replace('&apos;', "'").Replace('&amp;', '&') }
$inv = [Globalization.CultureInfo]::InvariantCulture
# The new value in the current value's form, or $null with $script:formErr set.
function Format-Value($entry, [string]$value) {
    $cur = $entry.Raw
    if ($cur -match '^(true|false)$') {
        if ($value -match '^(?i:true|false)$') { return $value.ToLowerInvariant() }
        $script:formErr = "$($entry.Path) is true/false, not '$value'"; return $null
    }
    if ($cur -match '^-?\d+$') {
        $n = 0L
        if ([long]::TryParse($value, [Globalization.NumberStyles]::AllowLeadingSign, $inv, [ref]$n)) { return $n.ToString($inv) }
        $script:formErr = "$($entry.Path) is an integer, not '$value'"; return $null
    }
    if ($cur -match '^-?\d+\.(\d+)$') {
        $places = $Matches[1].Length; $d = 0.0
        if ([double]::TryParse($value, [Globalization.NumberStyles]::Float, $inv, [ref]$d)) { return $d.ToString("F$places", $inv) }
        $script:formErr = "$($entry.Path) is a number, not '$value'"; return $null
    }
    return [Security.SecurityElement]::Escape($value)
}
function Split-Items([string[]]$list) { return @($list | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne '' }) }
# name=value items -> list of @{ Entry; Value(formatted); Given }; prints every error and returns $null on any.
function Resolve-Pairs([string[]]$list, [string]$what) {
    $out = @(); $bad = $false
    foreach ($item in (Split-Items $list)) {
        $eq = $item.IndexOf('=')
        if ($eq -lt 1) { Write-Host "error: $what item '$item' is not name=value"; $bad = $true; continue }
        $key = $item.Substring(0, $eq).Trim(); $val = $item.Substring($eq + 1).Trim()
        $e = Find-Entry $key
        if ($e -is [string]) { Write-Host "error: $e"; $bad = $true; continue }
        $script:formErr = $null
        $f = Format-Value $e $val
        if ($null -eq $f) { Write-Host "error: $script:formErr"; $bad = $true; continue }
        $out += @{ Entry = $e; Value = $f; Given = $val }
    }
    if ($bad) { return $null }
    return ,$out
}
function Get-Show([string]$key) {
    $e = Find-Entry $key
    if ($e -is [string]) { return $null }
    return (ConvertFrom-Xml $e.Raw)
}

# ---- -Check: report whether the file still holds the given values ----
if ($Check) {
    $pairs = Resolve-Pairs $Check '-Check'
    if ($null -eq $pairs) { Write-Host 'nothing checked'; exit 1 }
    $miss = 0; $parts = @()
    foreach ($p in $pairs) {
        $holds = $p.Entry.Raw -ceq $p.Value
        if (-not $holds) { $miss++ }
        $parts += ('{0} {1}{2}' -f $p.Entry.Path, (ConvertFrom-Xml $p.Entry.Raw), $(if ($holds) { ' (held)' } else { " (NOT held; wanted $(ConvertFrom-Xml $p.Value))" }))
    }
    Write-Host ('title settings check: {0} of {1} held: {2}' -f ($pairs.Count - $miss), $pairs.Count, ($parts -join ', '))
    if ($miss -gt 0) { exit 2 }
    exit 0
}

# ---- -Get: print values ----
if ($Get) {
    $bad = $false
    foreach ($k in (Split-Items $Get)) {
        $e = Find-Entry $k
        if ($e -is [string]) { Write-Host "error: $e"; $bad = $true } else { Write-Host ('{0} = {1}' -f $e.Path, (ConvertFrom-Xml $e.Raw)) }
    }
    if ($bad) { exit 1 }
    exit 0
}

# ---- changes: -Width/-Height, -FsrQuality, -Set; all applied in one pass ----
$edits = @{}   # Start -> @{ Entry; Value }
if ($Set) {
    $pairs = Resolve-Pairs $Set '-Set'
    if ($null -eq $pairs) { Write-Host 'nothing changed'; exit 1 }
    foreach ($p in $pairs) { $edits[$p.Entry.Start] = $p }
}
if ($Width -gt 0 -and $Height -gt 0) {
    foreach ($kv in @(@('resolutionFullscreen.width', $Width), @('resolutionFullscreen.height', $Height))) {
        $e = Find-Entry $kv[0]; if ($e -isnot [string]) { $edits[$e.Start] = @{ Entry = $e; Value = "$($kv[1])" } }
    }
}
if ($FsrQuality -ge 0) {
    $e = Find-Entry 'graphics.fsrQuality'; if ($e -isnot [string]) { $edits[$e.Start] = @{ Entry = $e; Value = "$FsrQuality" } }
}
$newText = $text
foreach ($start in ($edits.Keys | Sort-Object -Descending)) {
    $ed = $edits[$start]
    $newText = $newText.Substring(0, $start) + $ed.Value + $newText.Substring($start + $ed.Entry.Length)
}
$changed = $newText -cne $text
# Backups and the write: any failure is an error (exit 1), with the file as it was and no new .before-set left.
$madeBeforeSet = $false
try {
    if ($Set) {
        if (Test-Path $beforeSet) { Write-Host "note: $beforeSet already exists (an earlier -Set was not restored); kept it, so -RestoreSet goes back to the state before that -Set." }
        else { Copy-Item -LiteralPath $file -Destination $beforeSet -ErrorAction Stop; $madeBeforeSet = $true }
    }
    if ($changed -and -not (Test-Path $orig)) { Copy-Item -LiteralPath $file -Destination $orig -ErrorAction Stop }
    if ($changed -or $Set) {
        $body = $enc.GetBytes($newText)
        $outBytes = New-Object byte[] ($bomLen + $body.Length)
        if ($bomLen -gt 0) { [Array]::Copy($bytes, 0, $outBytes, 0, $bomLen) }
        [Array]::Copy($body, 0, $outBytes, $bomLen, $body.Length)
        [IO.File]::WriteAllBytes($file, $outBytes)
    }
} catch {
    Write-Host "error: writing $file failed: $($_.Exception.Message); nothing changed."
    try { [IO.File]::WriteAllBytes($file, $bytes) } catch { Write-Host "error: could not put back $file either" }
    if ($madeBeforeSet) { Remove-Item -LiteralPath $beforeSet -Force -ErrorAction SilentlyContinue }
    exit 1
}
# The indexed spans are from before the edits, so the summary takes edited values from $edits.

function Get-Now([string]$key) {
    foreach ($ed in $edits.Values) { if ($ed.Entry.Path -ieq $key -or $ed.Entry.Path.EndsWith(".$key", [StringComparison]::OrdinalIgnoreCase)) { return (ConvertFrom-Xml $ed.Value) } }
    return (Get-Show $key)
}
Write-Host ("title settings: output {0}x{1}, fsrQuality {2}{3}" -f (Get-Now 'resolutionFullscreen.width'), (Get-Now 'resolutionFullscreen.height'), (Get-Now 'graphics.fsrQuality'), $(if ($changed) { ' (changed; original kept as settings.xml.orig)' } else { '' }))
if ($Set) {
    Write-Host ('title settings set: ' + (($pairs | ForEach-Object { '{0}={1}' -f $_.Entry.Path, (ConvertFrom-Xml $_.Value) }) -join ', ') + ' (before-set copy: settings.xml.before-set; -RestoreSet puts it back)')
}
if (-not $Set -and -not ($Width -gt 0 -and $Height -gt 0) -and $FsrQuality -lt 0) {
    # The knobs most worth knowing about, so a log of this output records them.
    $knobs = 'lodScale', 'smallCullThreshold', 'grassLod', 'rtDynamicShadows', 'rtLODLightShadows', 'shadowParticleShadows',
        'shadowLongShadows', 'maxTexUpgradesPerFrame', 'manualMipBias', 'waterReflectionResX', 'waterReflectionResY',
        'waterReflectionSSR', 'asyncComputeEnabled', 'transferQueuesEnabled', 'uiResolution.width', 'uiResolution.height',
        'graphicsQualityPreset', 'desiredFPS', 'frameRateLimit', 'vSync', 'motionBlur', 'ssroSampleCount',
        'decorationResolutionShift', 'vehicleHDCount', 'damageModelsEnabled', 'lowFrequencySoundUpdate', 'videoCardDescription'
    $shown = @()
    foreach ($k in $knobs) { $v = Get-Show $k; if ($null -ne $v) { $shown += "$k=$v" } }
    Write-Host ('title knobs: ' + ($shown -join ', '))
    if (Test-Path $beforeSet) { Write-Host 'title settings: a -Set is active (settings.xml.before-set exists; -RestoreSet puts it back)' }
}
exit 0
