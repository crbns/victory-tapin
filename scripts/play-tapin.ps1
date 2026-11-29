# Starts your own copy of the title with the low-memory settings this fork is tested with on an 8 GB card
# (RTX 3070 8 GB, Ryzen 9 3900X, 32 GB): Series S profile, 1920x1080 output with the title's own upscaler, no DLSS.
#
#   .\scripts\play-tapin.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe'
#   .\scripts\play-tapin.ps1 -Exe ... -Fps 30                    frames begin every 1/30 s (the title's own rate)
#   .\scripts\play-tapin.ps1 -Exe ... -NoRebar                   leave out the Resizable BAR buffers (VICTORY_WC_BAR)
#   .\scripts\play-tapin.ps1 -Exe ... -Stats                     a memory and texture-queue line in the log every 5 s
#   .\scripts\play-tapin.ps1 -Exe ... -TitleSettings keep        do not touch the title's own settings.xml
#   .\scripts\play-tapin.ps1 -Exe ... -More @{VICTORY_XMEM_USED='title'}   add or override switches ('' unsets one)
#   .\scripts\play-tapin.ps1 -Exe ... -More @{VICTORY_DLSS='1'; VICTORY_DLSS_MODE='performance'}
#                                                                DLSS (optional; NVIDIA's files, docs\dlss.md), as r35 was measured
#
# What each switch does is described in a comment where the code reads it (search the crates for its name), and
# README.md lists the important ones. Build first (README), or let this script build once. Run it from a normal
# window, not as administrator. Each run writes a log to %LOCALAPPDATA%\victory\logs; the title's saves and
# settings are under %LOCALAPPDATA%\victory\data and the shader and pipeline caches under %LOCALAPPDATA%\victory\cache
# (victory.toml or VICTORY_DATA_DIR / VICTORY_CACHE_DIR move them).
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('release', 'diag')][string]$Build = 'release',
    # 1080: the window and the title's output 1920x1080 (tested). 1440: 2560x1440 (not tested on this fork; more
    # card memory for the targets). keep: whatever the title's settings.xml says.
    [ValidateSet('1080', '1440', 'keep')][string]$Res = '1080',
    # Series X profile instead of Series S: renders at 2560x1440 (the image is patched) and needs far more card
    # memory than 8 GB gives. Not recommended here.
    [switch]$SeriesX,
    # Frames begin every 1/Fps s whatever the title asks (it asks 1/30). 1000, the default: no cap.
    [ValidateRange(1, 1000)][int]$Fps = 1000,
    # Without the buffers in card memory the CPU maps (needs Resizable BAR; without it the driver reports none and
    # this does nothing anyway).
    [switch]$NoRebar,
    # The 5 s texture and memory line (VICTORY_TEXTURE_STATS) and the card meter (VICTORY_CARD_METER) in the log.
    [switch]$Stats,
    # apply: the title's own detail settings this fork is tested with, put back after the run (see below).
    # keep: settings.xml is left alone.
    [ValidateSet('apply', 'keep')][string]$TitleSettings = 'apply',
    [hashtable]$More = @{}
)
$repo = Split-Path $PSScriptRoot -Parent
$settings = [ordered]@{
    # --- Base (the line every fork of trustno1-coder/VIctory-NVIDIA starts from) ---
    # Submission and copy machinery
    VICTORY_THIN = '1'; VICTORY_JOIN_PARTS = '8'; VICTORY_RELAY = '2'; VICTORY_RELAY_COPY = '1'; VICTORY_WIDE_BACK = '1'
    VICTORY_CARD_REHASH_RUNS = '1'; VICTORY_JOIN_COPIES = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_CARD_BUFFERS_MIN_KB = '64'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_INDIRECT_BATCH = '2'
    VICTORY_UPLOAD_AHEAD = '1'; VICTORY_SHOW_AFTER = '1'; VICTORY_MAP_THREADS = '1'
    # No keep-awake compute loop between submissions (as in Kemerd's launchers; runkis measured +6 % and half the
    # hitches on NVIDIA). If clocks drop in CPU gaps, set the driver's power mode to maximum performance.
    VICTORY_CARD_AWAKE = '0'
    # Shader writes into big write-combined copies stay on the card
    VICTORY_WC_NO_BACK = '1'; VICTORY_WC_NO_BACK_MIN_KB = '1024'
    VICTORY_SOFT_VIEWS = 'copies'
    # Textures: pool with no blocks made ahead, 16 ms a pass, no catch-up, levels not on demand
    VICTORY_TEXTURE_POOL = '1'; VICTORY_RIPE_BLOCKS = '0'; VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_TEXTURE_CATCHUP = '0'
    VICTORY_TEXTURE_STAGE_MS = '16'; VICTORY_LEVELS_ON_DEMAND = '0'
    VICTORY_PRELUDE_UPLOADS = '1'; VICTORY_SHOW_NEW_LATER = '1'; VICTORY_POOL_SMALL = '0'; VICTORY_TABLED_REREAD = '1'
    VICTORY_QUEUE_HOST_TEXTURES = '0'
    # Descriptor heaps' records
    VICTORY_HEAP_SYNC_FIRST = '1'; VICTORY_SYNC_IN_PLACE = '1'; VICTORY_SPANS_QUICK = '1'; VICTORY_SYNC_FINE = '1'
    VICTORY_HEAP_SYNC_AT_SUBMIT = '1'
    # Light without the title's ray tracing: an estimate of indirect light and reflections; lamps capped at 6x the
    # frame's mean, shade filled from the title's own sky light
    VICTORY_AMBIENT = '0.8'; VICTORY_AMBIENT_AIR = '1.5'; VICTORY_AMBIENT_SPECULAR = '1'
    VICTORY_AMBIENT_LAMPS = '6'; VICTORY_AMBIENT_SKY_FILL = '0.5'
    VICTORY_EARLY_DEPTH = '1'
    # Left out: the decal heap's defragmentation and the heat-haze pass
    VICTORY_LEAVE_OUT = '02384a60fda6f2d0,731a39171b568298'
    VICTORY_PIPELINE_BOOK = '1'
    # Immediate samplers as a sampler table, and static samplers made in a fixed, saved order, so those pipelines
    # stay in the pipeline library (about 1,200 of them are otherwise compiled by the driver at every start)
    VICTORY_PIPELINE_SAMPLER_TABLE = '1'; VICTORY_LIBRARY_SAMPLER_ORDER = '1'

    # --- Kemerd's fast set (VIctory-NVIDIA-RT -Fast) ---
    VICTORY_PIPELINE_WAIT_ONCE = '1'; VICTORY_PIPELINE_WAIT_BACKLOG = '64'; VICTORY_PIPELINE_SLOW_WORKERS = '8'
    VICTORY_TEXTURE_LOOK_ONCE = '1'; VICTORY_TEXTURE_READ_AHEAD = '1'; VICTORY_STAGING_NO_ZERO = '1'
    VICTORY_SEND_COPIED_FIND = '1'; VICTORY_FILES_BUFFERED = '1'
    VICTORY_MEMORY_FRESH = '1'; VICTORY_MEMORY_ARENAS_AHEAD = '1'; VICTORY_MEMORY_QUIET = '1'
    VICTORY_MEMORY_LAND_SENT = '1'; VICTORY_MEMORY_ASK_RUNS = '1'; VICTORY_MEMORY_LEAN = '1'
    VICTORY_MEMORY_DIRTY = '1'; VICTORY_MEMORY_BUFFER_FAULTS = '1'; VICTORY_MEMORY_FAULT_PAGES = '40000'
    VICTORY_REFRESH_PROBE_US = '300'; VICTORY_DECLARE_ACROSS_LISTS = '1'; VICTORY_REFRESH_PROBE_TEXTURES = '1'
    VICTORY_REFRESH_SET = '1'; VICTORY_TITLE_WRITE_RANGE = '1'; VICTORY_UNDER_PARTS = '1'
    # The submitting thread sends on its own thread; Present waits for it (the start-up crash fix of this fork)
    VICTORY_SEND_THREAD = '1'
    VICTORY_REFRESH_SPLIT = '1'; VICTORY_WAIT_SPLIT = '1'; VICTORY_DSTORAGE_STATS = '1'
    # Graphics pipelines from the title's pieces (compute from pieces stays off)
    VICTORY_PIPELINE_PIECES = '1'; VICTORY_PIPELINE_PIECES_REFUSE_UNTRANSLATED = '1'; VICTORY_PIPELINE_PIECES_ONLY = 'graphics'

    # --- Memory (this fork) ---
    # A full card makes a smaller copy of a new texture (up to 2 top levels left out) instead of holding its slot
    # back for 8-20 s; the copy is made whole again when there is room
    VICTORY_TEXTURE_PRESSURE_SKIP = '2'
    # Textures never shown go before re-checks of textures already uploaded whole
    VICTORY_QUEUE_FRESH_FIRST = '1'
    # Render targets, depth, UAV textures and card buffers marked high residency priority, so an overshoot of the
    # budget demotes filled textures first
    VICTORY_RESIDENCY_PRIORITY = '1'
    # 1,536 MB of the card kept for the title's render targets
    VICTORY_CARD_ROOM_FOR_TARGETS_MB = '1536'; VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS = '5000'
    # Title buffers no shader writes (and big ones shaders write) mapped in card memory the CPU writes directly
    # (Resizable BAR): no second copy in the PC's memory and no copy pass for them
    VICTORY_WC_BAR = '1'
    # Under host memory pressure the oldest scratch chunks of other sizes go first; idle list allocators trimmed
    VICTORY_SCRATCH_EVICT = '1'; VICTORY_ALLOCATOR_TRIM = '1'
    # 64 KiB host buffers made ahead (256 of them in card memory)
    VICTORY_BUFFERS_AHEAD = '4096'; VICTORY_BUFFERS_AHEAD_CARD = '256'
    # Writes the guards do not see (DirectStorage and the like) open the host copies under them and make the
    # placed textures under them due again; refreshes of card copies moved by the card (DMA), not the CPU
    VICTORY_PAGE_WRITES = '1'; VICTORY_DMA_REFRESH = '1'

    # --- CPU and submission ---
    VICTORY_CARD_STEPS_LEAN = '1'; VICTORY_REFRESH_FAST = '1'; VICTORY_PORT_GUARD = '1'; VICTORY_METER_THREAD = '1'
    VICTORY_RELAY_LABELS_FIRST = '1'; VICTORY_TEXBACK_WORKER = '1'; VICTORY_TEXBACK_COVERED = '1'
    VICTORY_JOIN_SPIN_US = '100'; VICTORY_PLACED_ORDER = '1'; VICTORY_FILL_TITLE = '1'; VICTORY_LOOK_TRY_LOCK = '1'
    VICTORY_DYNAMIC_WAIT = '1'; VICTORY_SLOTS_EARLY = '1'; VICTORY_RELEASE_THREAD = '1'; VICTORY_WIDE_THREADS = '8'
    VICTORY_PASSES_HOT = '1'; VICTORY_PLACED_READS = '1'
    # Pipelines with a depth target and colour targets (the G-buffer) made before depth-only ones
    VICTORY_PIPELINE_COLOUR_FIRST = '1'

    # --- GPU ---
    # Fewer waits for idle: title waits with nothing recorded between them recorded as one
    VICTORY_SYNC_MERGE = '1'
    # Shader translation: exact multiply and min/max, the optimiser's full set, waterfall loops that pick the same
    # value collapsed (the decal classification pass: 148 -> 36 barriers), first-lane exchanges with 2 barriers
    # instead of 4. A changed translation re-translates once (about 100 s at the first start).
    VICTORY_LEGACY_MUL_EXACT = '1'; VICTORY_MINMAX_EXACT = '1'; VICTORY_SHADER_OPT = '127'
    VICTORY_MASK_PHI_SAME = '1'; VICTORY_EXCHANGE_JOIN = '1'
    # The screen probes' ray activation runs (left out otherwise without a structure builder): fewer stale probes,
    # less magenta or violet cast
    VICTORY_ACTIVATE_RAYS = '1'
    # The title hears its own memory use, not the whole process (it thought it was over its limit).
    VICTORY_XMEM_USED = 'title'
    # Texture correctness: retry after out-of-memory, fresh and re-checked slots in turns, no-wait refreshes that
    # took nothing made due again, no upload while a DirectStorage read writes the memory, BCPack decoder fixes.
    VICTORY_TEXTURE_OOM_RETRY = '1'; VICTORY_QUEUE_TURNS = '1'; VICTORY_NO_WAIT_FALLBACK = '1'; VICTORY_DS_HOLD = '1'
    VICTORY_BCPACK_FIXES = '1'
    # CPU: per-draw fast paths, write-watch askings that hold only their pages, helper and DirectStorage thread
    # priorities (r24: 16.7 fps at 6-7.5k draws, 15.5 at 7.5-9k, against 15.4 / 13.8 in r21).
    VICTORY_DRAW_FAST = '1'; VICTORY_ASK_HOLD_PAGES = '1'; VICTORY_HELPER_PRIORITY = '1'
    VICTORY_DS_PRIORITY = '-1'; VICTORY_DS_WORKERS = '12'
    # Shared-memory bounds and loop atomics in translated shaders.
    VICTORY_LDS_BOUNDS = '1'; VICTORY_LDS_LOOP_ATOMICS = '1'

    # --- r25-r35 (this fork): the set build r35 was tested with ---
    # Texture blocks: 4 kept spare, sparse blocks compacted into the fullest ones and given back (over the budget
    # 0 s in the r35 test run); card copies of title buffers capped at 1,024 MB.
    VICTORY_POOL_SPARE_BLOCKS = '4'; VICTORY_POOL_COMPACT = '1'; VICTORY_POOL_FULLEST = '1'
    VICTORY_CARD_BUFFERS_MB = '1024'
    # Textures are never shown before their data has landed: the neutral texture meanwhile, another texture for at
    # most 250 ms; small copies for slots without their own while the card is full (512 a pass, 48 MB a second);
    # the queue scanned in parts of 2,048; no compaction during a load burst.
    VICTORY_TEXTURE_SAFE_SHOW = '1'; VICTORY_TEXTURE_SUBSTITUTE_MS = '250'
    VICTORY_TEXTURE_RESCUE = '512'; VICTORY_TEXTURE_RESCUE_MB = '48'; VICTORY_QUEUE_SCAN_CHUNK = '2048'
    VICTORY_POOL_BURST_HOLD = '1'; VICTORY_TEXTURE_BURST_MS = '40'
    # Night picture: above EV -1 the auto-exposure opens only half as fast; coronas drawn with a quarter of their
    # light, flare stars at half their size (these edit the game's shaders: the first start re-translates them).
    VICTORY_EXPOSURE_MAX_OPEN = '-1:0.5'; VICTORY_CORONA_SCALE = '0.25'; VICTORY_GLARE_SCALE = '0.5'
    # Light without ray tracing: reflections of rays that hit nothing at most 10x the screen's mean, occlusion from
    # the room around a point, no sky fill indoors; glass and water texels the game traces lit by its own probe
    # programs instead of left black.
    VICTORY_AMBIENT_SPECULAR_BOUND = '10'; VICTORY_AMBIENT_ROOM = '1'; VICTORY_AMBIENT_INDOOR = '0.2'
    VICTORY_REFLECT_FALLBACK = '1'
    # CPU and card time: the ambient pass in about a third of the card time (same picture), fewer locks per refresh.
    VICTORY_AMBIENT_FAST = '1'; VICTORY_FILL_TITLE_FAST = '1'; VICTORY_CARD_STEPS_FAST = '1'
    # The NVIDIA view heap map stays off (experimental, slower).
    VICTORY_VIEW_REMAP = '0'
}
if ($Fps -gt 0) { $settings.VICTORY_FRAME_INTERVAL_US = [string][int][math]::Round(1000000 / $Fps) }
if ($Res -eq '1080') { $settings.VICTORY_DISPLAY_MODE = '1920x1080' }
elseif ($Res -eq '1440') { $settings.VICTORY_DISPLAY_MODE = '2560x1440' }
if ($SeriesX) { $settings.VICTORY_NATIVE_1440P = '1' }
if ($NoRebar) { $settings.Remove('VICTORY_WC_BAR') }
if ($Stats) { $settings.VICTORY_TEXTURE_STATS = '1'; $settings.VICTORY_CARD_METER = '1' }
foreach ($k in $More.Keys) {
    if ("$($More[$k])" -eq '') { $settings.Remove($k) } else { $settings[$k] = [string]$More[$k] }
}
$console = if ($SeriesX) { 'series-x' } else { 'series-s' }

# The title's own settings (its settings.xml, written by the title on its first run): output size, and the detail
# this fork is tested with on 8 GB: level-of-detail distance 0.7, small objects culled from 3 px, grass 0.5,
# interface at 1920x1080. They are put back after the run (scripts\title-settings.ps1 -RestoreSet); the output
# size is kept (the first change saves settings.xml.orig; -Restore puts that back).
$titleSet = 'lodScale=0.7,smallCullThreshold=3,grassLod=0.5,uiResolution.width=1920,uiResolution.height=1080'
$titleScript = Join-Path $PSScriptRoot 'title-settings.ps1'

$victory = Join-Path $repo "target\$Build\victory.exe"
if (-not (Test-Path $victory)) {
    # Not built yet: built here, once.
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { Write-Host "No $victory, and no cargo to build it with: install Rust (README), then start this again."; return }
    Write-Host 'Building the layer (a few minutes the first time) ...'
    Push-Location $repo
    try {
        if ($Build -eq 'diag') { cargo build --locked --profile diag -p victory --features diagnostics }
        else { cargo build --release --locked -p victory }
    } finally { Pop-Location }
    if (-not (Test-Path $victory)) { Write-Host "The build did not make $victory."; return }
}
if (-not (Test-Path -LiteralPath $Exe)) { Write-Host "No $Exe."; return }
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# Switches left over in this window are cleared; path settings stay (victory.toml gives them otherwise).
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR', 'VICTORY_STREAMLINE_DIR'
Get-ChildItem Env:VICTORY_* -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }

# The settings.xml the layer will use, found once the way it finds its data folder (VICTORY_DATA_DIR, else
# [paths] data_dir in VICTORY_CONFIG or victory.toml, else the default; title-settings.ps1 -WhereIs), and used for
# the edits, the check after the run and the restore. An edit counts as applied only when the helper says it worked.
$applied = $false
$titleFile = $null
$titleNote = 'title settings: left alone (-TitleSettings keep)'
if ($TitleSettings -eq 'apply') {
    $titleFile = & $titleScript -WhereIs -Root $repo
    if ($LASTEXITCODE -ne 0 -or -not $titleFile) {
        $titleFile = $null
        $titleNote = 'title settings: not changed (could not tell which settings.xml the layer uses; see above)'
    } elseif (-not (Test-Path -LiteralPath $titleFile)) {
        $titleNote = "title settings: not changed (no $titleFile yet; the title writes it on its first run)"
        $titleFile = $null
    } else {
        Write-Host "Title settings: $titleFile"
        $sized = 0
        if ($Res -eq '1080') { & $titleScript -Path $titleFile -Width 1920 -Height 1080; $sized = $LASTEXITCODE }
        elseif ($Res -eq '1440') { & $titleScript -Path $titleFile -Width 2560 -Height 1440; $sized = $LASTEXITCODE }
        if ($sized -ne 0) { Write-Host "Warning: setting the title's output size failed (exit $sized); it keeps its own." }
        & $titleScript -Path $titleFile -Set $titleSet
        if ($LASTEXITCODE -eq 0) {
            $applied = $true
            $titleNote = "title settings: $titleFile set $titleSet (output size exit $sized), put back after the run"
        } else {
            $titleNote = "title settings: $titleFile NOT changed (the helper's -Set failed, exit $LASTEXITCODE)"
            Write-Host "Warning: the title's detail settings were not changed (exit $LASTEXITCODE); the run goes on without them."
        }
    }
}

$logs = Join-Path $env:LOCALAPPDATA 'victory\logs'; New-Item -ItemType Directory -Force $logs | Out-Null
$log = Join-Path $logs ('tapin-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date))
$writer = [IO.StreamWriter]::new($log, $false, [Text.UTF8Encoding]::new($false)); $writer.AutoFlush = $true
$writer.WriteLine("# console=$console build=$Build switches: " + (($settings.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))
$writer.WriteLine("# $titleNote")
Write-Host "Log: $log"
Push-Location $repo   # victory.toml is read from here
try { & $victory run $Exe --console $console --execute 2>&1 | ForEach-Object { $line = "$_"; $writer.WriteLine($line); $line } }
finally {
    Pop-Location
    if ($applied) {
        # What the title kept of the edits (it may rewrite them, e.g. its Series S preset), then put back.
        $kept = ((& $titleScript -Path $titleFile -Check $titleSet 6>&1) | ForEach-Object { "$_" }) -join ' '
        $writer.WriteLine("# after the run: $kept")
        Write-Host $kept
        & $titleScript -Path $titleFile -RestoreSet
        if ($LASTEXITCODE -ne 0) {
            $writer.WriteLine("# title settings: restoring $titleFile failed (exit $LASTEXITCODE); its .before-set copy is kept")
            Write-Host "Warning: putting the title's settings back failed; run scripts\title-settings.ps1 -Path '$titleFile' -RestoreSet"
        }
    }
    $writer.Dispose()
}
