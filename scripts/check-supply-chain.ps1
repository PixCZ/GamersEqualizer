<#
.SYNOPSIS
  Compile-time supply-chain and static PE verification gate for GamersEqualizer.

.DESCRIPTION
  Enforces the zero-network invariant without Python or external dependencies.
  Compatible with Windows PowerShell 5.1 and PowerShell 7 (pwsh).

  -SelfTest     Runs synthetic PE64 parser, import, delay-import, ordinal, string, and hardening tests.
  -Deps         Scans own sources (crates/), Cargo.lock resolved for x86_64-pc-windows-msvc,
                proc-macro / build.rs allowlists, requested Windows networking features, and
                dependency sources for network tokens and pre-main constructors.
  -Binary       Inspects compiled PE binaries for forbidden network DLL/symbol imports (regular and
                delay-load), forbidden dynamic-load network strings (ASCII and UTF-16LE), and PE
                hardening flags (ASLR, HighEntropyVA on PE64, DEP, Control Flow Guard).
  -NoHardening  Skips PE hardening assertions (only for unhardened test binaries).

.EXAMPLE
  pwsh scripts/check-supply-chain.ps1 -SelfTest -Deps
  .\scripts\check-supply-chain.ps1 -Binary target\dist\gamersequalizer.exe, target\apo-dist\gamersequalizer_apo.dll
#>
param(
  [switch]$SelfTest,
  [switch]$Deps,
  [string[]]$Binary = @(),
  [switch]$NoHardening
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

if (-not ($SelfTest -or $Deps -or $Binary.Count -gt 0)) {
  Write-Host 'Usage: check-supply-chain.ps1 [-SelfTest] [-Deps] [-Binary <path,...>] [-NoHardening]' -ForegroundColor Yellow
  exit 2
}

$Latin1 = [Text.Encoding]::GetEncoding(28591)

# --- Policy lists -------------------------------------------------------------------------------

$OwnSourceForbiddenRe = [regex]::new(
  '\b(?:std::net|TcpStream|TcpListener|UdpSocket|reqwest|ureq|hyper|surf|isahc|attohttpc|rustls|native_tls|ws2_32|WinHttp|InternetOpen|URLDownload|WSASocket|WSAConnect)\b',
  [Text.RegularExpressions.RegexOptions]::Compiled
)

$ForbiddenCrates = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  'tokio', 'reqwest', 'ureq', 'minreq', 'hyper', 'hyper-util', 'curl', 'curl-sys',
  'surf', 'isahc', 'attohttpc', 'rustls', 'webpki', 'rustls-webpki', 'native-tls',
  'openssl', 'openssl-sys', 'ring', 'aws-lc-rs', 'schannel', 'security-framework',
  'tungstenite', 'async-std', 'async-io', 'async-net', 'smol', 'polling', 'socket2',
  'mio', 'http', 'h2', 'h3', 'quinn', 'dns-lookup', 'hickory-resolver',
  'trust-dns-resolver', 'libssh2-sys', 'git2', 'gix-transport', 'tonic', 'zbus'
), [StringComparer]::Ordinal)

$WindowsForbiddenFeatureRe = [regex]::new(
  '(?:Networking|WinSock|WinHttp|WinInet|HttpServer|Win32_Web)',
  ([Text.RegularExpressions.RegexOptions]::IgnoreCase -bor [Text.RegularExpressions.RegexOptions]::Compiled)
)

$ProcMacroAllowlist = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  'borsh-derive', 'bytemuck_derive', 'const-random-macro', 'derive-new', 'derive_more-impl',
  'document-features', 'jiff-static', 'pastey', 'prost-derive', 'rustversion',
  'serde_derive', 'thiserror-impl', 'tracing-attributes', 'visibility', 'windows-implement',
  'windows-interface', 'zerocopy-derive'
), [StringComparer]::Ordinal)

$BuildScriptAllowlist = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  'ahash', 'anyhow', 'ash', 'borsh', 'cpufeatures', 'crc32fast', 'crossbeam-deque',
  'crossbeam-epoch', 'crossbeam-utils', 'crunchy', 'erased-serde', 'filetime', 'getrandom',
  'glutin_wgl_sys', 'khronos-egl', 'khronos_api', 'libc', 'libm', 'matrixmultiply', 'muda',
  'naga', 'num-traits', 'parking_lot_core', 'proc-macro2', 'quote', 'rayon-core',
  'rustversion', 'serde', 'serde_core', 'serde_json', 'thiserror', 'tiny-keccak',
  'tract-linalg', 'tray-icon', 'typeid', 'unicode-general-category', 'vswhom-sys',
  'walkdir', 'wgpu', 'wgpu-core', 'wgpu-hal', 'windows_x86_64_msvc', 'winit', 'zerocopy',
  'zmij'
), [StringComparer]::Ordinal)

$DepScanExts = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  '.rs', '.c', '.cc', '.cpp', '.h', '.hpp'
), [StringComparer]::OrdinalIgnoreCase)

$DepSourceForbiddenRe = [regex]::new(
  '\b(?:std::net|TcpStream|TcpListener|UdpSocket|ws2_32|WinHttp|InternetOpen|URLDownload|WSASocket|WSAConnect|SOCK_STREAM|AF_INET|getaddrinfo|libcurl|NSURLSession|CFNetwork)\b|Device\\\\Afd|Device\\Afd',
  [Text.RegularExpressions.RegexOptions]::Compiled
)

$PreMainConstructorRe = [regex]::new(
  '\.CRT\$|__attribute__\s*\(\s*\(\s*constructor|\.init_array|__mod_init_func|\blink_section\b',
  [Text.RegularExpressions.RegexOptions]::Compiled
)

$DepTokenExemptions = @{
  'arrayvec'    = @('TcpStream', 'std::net')
  'borsh'       = @('TcpStream')
  'jobserver'   = @('TcpListener', 'TcpStream', 'std::net')
  'libc'        = @('AF_INET', 'SOCK_STREAM', 'getaddrinfo')
  'log'         = @('std::net')
  'quote'       = @('std::net')
  'serde'       = @('std::net')
  'serde_core'  = @('std::net')
  'serde_json'  = @('TcpListener', 'TcpStream', 'std::net')
  'windows'     = @('AF_INET', 'SOCK_STREAM', 'WSAConnect', 'WinHttp', 'getaddrinfo', 'std::net', 'ws2_32')
  'windows-sys' = @('AF_INET', 'SOCK_STREAM', 'WSAConnect', 'WinHttp', 'getaddrinfo', 'ws2_32')
}

$PreMainExemptions = @{
  'inventory'  = @('.CRT$', '.init_array', '__mod_init_func', 'link_section')
  'libc'       = @('link_section')
  'libloading' = @('.init_array')
  'winit'      = @('.CRT$', 'link_section')
}

$PeForbiddenDlls = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  'wsock32.dll', 'mswsock.dll', 'winhttp.dll', 'wininet.dll', 'urlmon.dll',
  'dnsapi.dll', 'httpapi.dll', 'websocket.dll', 'webservices.dll', 'cryptnet.dll',
  'rasapi32.dll', 'wlanapi.dll', 'fwpuclnt.dll', 'netapi32.dll', 'iphlpapi.dll'
), [StringComparer]::OrdinalIgnoreCase)

# Rust std on Windows can reference WSACleanup (#116) without performing network I/O.
$PeWs2BenignAllowed = [System.Collections.Generic.HashSet[string]]::new([string[]]@(
  'WSACleanup', '#116'
), [StringComparer]::Ordinal)

# No http:// / https:// ban: the UI legitimately opens autoeq.app, squig.link, and GitHub links.
$BinaryForbiddenStrings = @(
  'ws2_32', 'wsock32', 'mswsock', 'winhttp', 'wininet', 'urlmon.dll', 'dnsapi.dll',
  'httpapi.dll', 'cryptnet.dll', 'device\afd', 'winhttpopen', 'internetopen',
  'urldownloadtofile', 'wsasocket', 'wsaconnect'
)

$PeMachineAmd64             = 0x8664
$PeDllCharHighEntropyVa     = 0x0020
$PeDllCharDynamicBase       = 0x0040
$PeDllCharNxCompat          = 0x0100
$PeDllCharGuardCf           = 0x4000

# --- Helpers ------------------------------------------------------------------------------------

function ConvertFrom-LargeJson([string]$Json) {
  if ($PSVersionTable.PSEdition -eq 'Core') {
    return ConvertFrom-Json -InputObject $Json -AsHashtable
  }
  Add-Type -AssemblyName System.Web.Extensions
  $ser = New-Object System.Web.Script.Serialization.JavaScriptSerializer
  $ser.MaxJsonLength = [int]::MaxValue
  return $ser.DeserializeObject($Json)
}

function Get-U16([byte[]]$Data, [int]$Offset) {
  return [BitConverter]::ToUInt16($Data, $Offset)
}

function Get-U32([byte[]]$Data, [int]$Offset) {
  return [BitConverter]::ToUInt32($Data, $Offset)
}

function Get-U64([byte[]]$Data, [int]$Offset) {
  return [BitConverter]::ToUInt64($Data, $Offset)
}

function Read-CStrSpan([byte[]]$Data, [int]$Offset) {
  if ($Offset -lt 0 -or $Offset -ge $Data.Length) {
    return [pscustomobject]@{ Text = ''; Start = $Offset; End = $Offset }
  }
  $end = [Array]::IndexOf($Data, [byte]0, $Offset)
  if ($end -lt 0) { $end = $Data.Length }
  $text = [Text.Encoding]::ASCII.GetString($Data, $Offset, $end - $Offset)
  return [pscustomobject]@{ Text = $text; Start = $Offset; End = $end }
}

function Get-PackageFiles([string]$Dir) {
  $stack = New-Object System.Collections.Generic.Stack[string]
  $stack.Push($Dir)
  $files = New-Object System.Collections.Generic.List[string]
  while ($stack.Count -gt 0) {
    $cur = $stack.Pop()
    try {
      foreach ($sub in [IO.Directory]::GetDirectories($cur)) {
        $leaf = [IO.Path]::GetFileName($sub)
        if ($leaf -eq 'target' -or $leaf -eq '.git') { continue }
        $stack.Push($sub)
      }
      foreach ($f in [IO.Directory]::GetFiles($cur)) {
        $ext = [IO.Path]::GetExtension($f)
        if ($DepScanExts.Contains($ext)) {
          $files.Add($f)
        }
      }
    } catch {
      # Skip unreadable directories.
    }
  }
  return $files
}

function Test-OwnSources {
  $errors = New-Object System.Collections.Generic.List[string]
  $cratesDir = Join-Path $RepoRoot 'crates'
  if (-not (Test-Path -LiteralPath $cratesDir)) {
    $errors.Add("missing crates/ directory at $cratesDir")
    return $errors
  }
  $stack = New-Object System.Collections.Generic.Stack[string]
  $stack.Push($cratesDir)
  while ($stack.Count -gt 0) {
    $cur = $stack.Pop()
    foreach ($sub in [IO.Directory]::GetDirectories($cur)) {
      $leaf = [IO.Path]::GetFileName($sub)
      if ($leaf -eq 'target' -or $leaf -eq '.git') { continue }
      $stack.Push($sub)
    }
    foreach ($f in [IO.Directory]::GetFiles($cur, '*.rs')) {
      $lines = [IO.File]::ReadAllLines($f, [Text.Encoding]::UTF8)
      for ($i = 0; $i -lt $lines.Count; $i++) {
        $m = $OwnSourceForbiddenRe.Match($lines[$i])
        if ($m.Success) {
          $rel = $f.Substring($RepoRoot.Length + 1).Replace('\', '/')
          $errors.Add("${rel}:$($i + 1): forbidden network token ``$($m.Value)``")
        }
      }
    }
  }
  return $errors
}

function Test-Deps {
  $errors = New-Object System.Collections.Generic.List[string]
  foreach ($e in (Test-OwnSources)) { $errors.Add($e) }

  $oldEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  $metaLines = & cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc --locked 2>&1
  $metaExit = $LASTEXITCODE
  $ErrorActionPreference = $oldEap
  if ($metaExit -ne 0) {
    $msg = ($metaLines | ForEach-Object { "$_" }) -join ' '
    $errors.Add("cargo metadata failed (exit $metaExit): $msg")
    return $errors
  }

  $rawJson = ($metaLines | Where-Object { $_ -is [string] -or $_.GetType().Name -ne 'ErrorRecord' }) -join "`n"
  $meta = ConvertFrom-LargeJson $rawJson

  $pkgs = @{}
  foreach ($p in $meta['packages']) { $pkgs[$p['id']] = $p }
  $nodes = @{}
  foreach ($n in $meta['resolve']['nodes']) { $nodes[$n['id']] = $n }
  $ws = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
  foreach ($id in $meta['workspace_members']) { [void]$ws.Add($id) }

  # Walk only packages resolved for x86_64-pc-windows-msvc from workspace members.
  $seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
  $queue = New-Object System.Collections.Generic.Stack[string]
  foreach ($id in $ws) { $queue.Push($id) }
  while ($queue.Count -gt 0) {
    $nid = $queue.Pop()
    if (-not $seen.Add($nid)) { continue }
    if (-not $nodes.ContainsKey($nid)) { continue }
    foreach ($dep in $nodes[$nid]['deps']) {
      $queue.Push($dep['pkg'])
    }
  }

  $scannedDirs = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($pkgId in $seen) {
    $pkg = $pkgs[$pkgId]
    $node = $nodes[$pkgId]
    $name = [string]$pkg['name']
    $isWs = $ws.Contains($pkgId)

    # Check requested Windows networking features from every crate in the Windows graph
    # (avoids false positives from windows-sys's internal Win32_UI_Shell/FileSystem -> WinSock edges).
    if ($null -ne $pkg['dependencies']) {
      foreach ($dep in $pkg['dependencies']) {
        $depName = [string]$dep['name']
        if ($depName -like 'windows*' -and $null -ne $dep['features']) {
          foreach ($feat in $dep['features']) {
            if ($WindowsForbiddenFeatureRe.IsMatch([string]$feat)) {
              $errors.Add("crate ``$name`` requests forbidden Windows networking feature ``$feat`` on ``$depName``")
            }
          }
        }
      }
    }

    if ($isWs) { continue }

    if ($ForbiddenCrates.Contains($name)) {
      $errors.Add("forbidden network/async crate in Windows graph: ``$name``")
    }

    if ($name -eq 'windows' -and $null -ne $node['features']) {
      foreach ($feat in $node['features']) {
        if ($WindowsForbiddenFeatureRe.IsMatch([string]$feat)) {
          $errors.Add("forbidden active Windows networking feature ``$feat`` on ``windows``")
        }
      }
    }

    foreach ($target in $pkg['targets']) {
      $kinds = $target['kind']
      if ($kinds -contains 'proc-macro' -and -not $ProcMacroAllowlist.Contains($name)) {
        $errors.Add("unapproved proc-macro crate in Windows graph: ``$name``")
      }
      if ($kinds -contains 'custom-build' -and -not $BuildScriptAllowlist.Contains($name)) {
        $errors.Add("unapproved build.rs (custom-build) crate in Windows graph: ``$name``")
      }
    }

    $pkgDir = [IO.Path]::GetDirectoryName([string]$pkg['manifest_path'])
    if ([string]::IsNullOrEmpty($pkgDir) -or -not (Test-Path -LiteralPath $pkgDir) -or -not $scannedDirs.Add($pkgDir)) {
      continue
    }

    $allowedTokens = if ($DepTokenExemptions.ContainsKey($name)) { $DepTokenExemptions[$name] } else { @() }
    $allowedPreMain = if ($PreMainExemptions.ContainsKey($name)) { $PreMainExemptions[$name] } else { @() }
    $unexpected = @{}
    $unexpectedPreMain = @{}

    foreach ($fp in (Get-PackageFiles $pkgDir)) {
      $txt = [IO.File]::ReadAllText($fp, [Text.Encoding]::UTF8)
      $rel = $fp.Substring($pkgDir.Length + 1).Replace('\', '/')
      foreach ($m in $DepSourceForbiddenRe.Matches($txt)) {
        $tok = $m.Value
        if ($allowedTokens -notcontains $tok) {
          if (-not $unexpected.ContainsKey($tok)) {
            $unexpected[$tok] = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
          }
          [void]$unexpected[$tok].Add($rel)
        }
      }
      foreach ($m in $PreMainConstructorRe.Matches($txt)) {
        $tok = $m.Value
        if ($allowedPreMain -notcontains $tok) {
          if (-not $unexpectedPreMain.ContainsKey($tok)) {
            $unexpectedPreMain[$tok] = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
          }
          [void]$unexpectedPreMain[$tok].Add($rel)
        }
      }
    }

    foreach ($tok in ($unexpected.Keys | Sort-Object)) {
      $sample = (($unexpected[$tok] | Sort-Object) | Select-Object -First 3) -join ', '
      $errors.Add("unexpected network token ``$tok`` in dependency ``$name`` ($sample)")
    }
    foreach ($tok in ($unexpectedPreMain.Keys | Sort-Object)) {
      $sample = (($unexpectedPreMain[$tok] | Sort-Object) | Select-Object -First 3) -join ', '
      $errors.Add("unexpected pre-main constructor ``$tok`` in dependency ``$name`` ($sample)")
    }
  }

  return $errors
}

# --- PE parsing & binary checks -----------------------------------------------------------------

function Read-PeInfo([byte[]]$Data) {
  if ($Data.Length -lt 0x40 -or $Data[0] -ne 0x4D -or $Data[1] -ne 0x5A) {
    throw 'not a valid MZ/PE image'
  }
  $eLfanew = [int](Get-U32 $Data 0x3C)
  if ($eLfanew + 24 -gt $Data.Length -or
      $Data[$eLfanew] -ne 0x50 -or $Data[$eLfanew + 1] -ne 0x45 -or
      $Data[$eLfanew + 2] -ne 0 -or $Data[$eLfanew + 3] -ne 0) {
    throw 'missing PE signature'
  }

  $coffOff = $eLfanew + 4
  $machine = [int](Get-U16 $Data $coffOff)
  $numSections = [int](Get-U16 $Data ($coffOff + 2))
  $sizeOptHdr = [int](Get-U16 $Data ($coffOff + 16))
  $optOff = $coffOff + 20
  if ($optOff + $sizeOptHdr -gt $Data.Length -or $sizeOptHdr -lt 96) {
    throw 'invalid optional header size'
  }

  $magic = [int](Get-U16 $Data $optOff)
  if ($magic -eq 0x10B) {
    $isPe64 = $false
    $imageBase = [uint64](Get-U32 $Data ($optOff + 28))
    $numRvaOff = $optOff + 92
    $dataDirOff = $optOff + 96
  } elseif ($magic -eq 0x20B) {
    $isPe64 = $true
    $imageBase = Get-U64 $Data ($optOff + 24)
    $numRvaOff = $optOff + 108
    $dataDirOff = $optOff + 112
  } else {
    throw ('unsupported PE optional header magic 0x{0:x}' -f $magic)
  }

  if ($numRvaOff + 4 -gt $optOff + $sizeOptHdr) {
    throw 'truncated PE optional header'
  }
  $dllCharacteristics = [int](Get-U16 $Data ($optOff + 70))
  $numRva = [int](Get-U32 $Data $numRvaOff)

  $secOff = $optOff + $sizeOptHdr
  if ($secOff + $numSections * 40 -gt $Data.Length) {
    throw 'truncated PE section table'
  }

  $sections = New-Object System.Collections.Generic.List[object]
  for ($i = 0; $i -lt $numSections; $i++) {
    $sOff = $secOff + $i * 40
    $sections.Add([pscustomobject]@{
      VSize   = [uint64](Get-U32 $Data ($sOff + 8))
      VA      = [uint64](Get-U32 $Data ($sOff + 12))
      RawSize = [uint64](Get-U32 $Data ($sOff + 16))
      RawPtr  = [uint64](Get-U32 $Data ($sOff + 20))
    })
  }

  function ConvertTo-FileOffset([uint64]$Rva) {
    if ($Rva -eq 0) { return -1 }
    foreach ($s in $sections) {
      $span = if ($s.VSize -gt $s.RawSize) { $s.VSize } else { $s.RawSize }
      if ($Rva -ge $s.VA -and $Rva -lt ($s.VA + $span)) {
        $rel = $Rva - $s.VA
        if ($rel -lt $s.RawSize) {
          $off = [int]($s.RawPtr + $rel)
          if ($off -lt $Data.Length) { return $off }
        }
      }
    }
    return -1
  }

  function Get-DataDir([int]$Index) {
    if ($Index -ge $numRva) { return [pscustomobject]@{ Rva = [uint64]0; Size = [uint64]0 } }
    $entryOff = $dataDirOff + $Index * 8
    if ($entryOff + 8 -gt $optOff + $sizeOptHdr) {
      return [pscustomobject]@{ Rva = [uint64]0; Size = [uint64]0 }
    }
    return [pscustomobject]@{
      Rva  = [uint64](Get-U32 $Data $entryOff)
      Size = [uint64](Get-U32 $Data ($entryOff + 4))
    }
  }

  $ws2Spans = New-Object System.Collections.Generic.List[object]
  $imports = @{}

  function Read-Thunks([uint64]$ThunkRva, [bool]$RecordSpans) {
    $syms = New-Object System.Collections.Generic.List[string]
    $off = ConvertTo-FileOffset $ThunkRva
    if ($off -lt 0) { return $syms }
    $step = if ($isPe64) { 8 } else { 4 }
    $ordMask = if ($isPe64) { [uint64]1 -shl 63 } else { [uint64]1 -shl 31 }
    while ($off + $step -le $Data.Length) {
      $val = if ($isPe64) { Get-U64 $Data $off } else { [uint64](Get-U32 $Data $off) }
      if ($val -eq 0) { break }
      if (($val -band $ordMask) -ne 0) {
        $syms.Add("#$($val -band 0xFFFF)")
      } else {
        $hintRva = $val -band ($ordMask - 1)
        $hintOff = ConvertTo-FileOffset $hintRva
        if ($hintOff -ge 0 -and $hintOff + 2 -lt $Data.Length) {
          $span = Read-CStrSpan $Data ($hintOff + 2)
          if ($RecordSpans) { $ws2Spans.Add($span) }
          $syms.Add($span.Text)
        }
      }
      $off += $step
    }
    return $syms
  }

  function Add-Imports([string]$Dll, [System.Collections.Generic.List[string]]$Syms) {
    if (-not $imports.ContainsKey($Dll)) {
      $imports[$Dll] = New-Object System.Collections.Generic.List[string]
    }
    foreach ($s in $Syms) { $imports[$Dll].Add($s) }
  }

  # IMAGE_DIRECTORY_ENTRY_IMPORT (index 1)
  $impDir = Get-DataDir 1
  if ($impDir.Rva -ne 0) {
    $impOff = ConvertTo-FileOffset $impDir.Rva
    if ($impOff -lt 0) { throw ('invalid import directory RVA 0x{0:x}' -f $impDir.Rva) }
    while ($impOff + 20 -le $Data.Length) {
      $origFirst = [uint64](Get-U32 $Data $impOff)
      $nameRva = [uint64](Get-U32 $Data ($impOff + 12))
      $firstThunk = [uint64](Get-U32 $Data ($impOff + 16))
      if ($origFirst -eq 0 -and $nameRva -eq 0 -and $firstThunk -eq 0) { break }
      $nameOff = ConvertTo-FileOffset $nameRva
      if ($nameOff -ge 0) {
        $dllSpan = Read-CStrSpan $Data $nameOff
        $isWs2 = $dllSpan.Text.ToLowerInvariant() -eq 'ws2_32.dll'
        if ($isWs2) { $ws2Spans.Add($dllSpan) }
        $thunkRva = if ($origFirst -ne 0) { $origFirst } else { $firstThunk }
        Add-Imports $dllSpan.Text (Read-Thunks $thunkRva $isWs2)
      }
      $impOff += 20
    }
  }

  # IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT (index 13)
  $dimpDir = Get-DataDir 13
  if ($dimpDir.Rva -ne 0) {
    $dimpOff = ConvertTo-FileOffset $dimpDir.Rva
    if ($dimpOff -lt 0) { throw ('invalid delay-import directory RVA 0x{0:x}' -f $dimpDir.Rva) }
    while ($dimpOff + 32 -le $Data.Length) {
      $attrs = Get-U32 $Data $dimpOff
      $nameVal = [uint64](Get-U32 $Data ($dimpOff + 4))
      $iatVal = [uint64](Get-U32 $Data ($dimpOff + 12))
      $intVal = [uint64](Get-U32 $Data ($dimpOff + 16))
      if ($attrs -eq 0 -and $nameVal -eq 0 -and $intVal -eq 0) { break }
      $rvaMode = ($attrs -band 1) -ne 0
      $nRva = if ($rvaMode) { $nameVal } elseif ($nameVal -ge $imageBase) { $nameVal - $imageBase } else { [uint64]0 }
      $nameOff = ConvertTo-FileOffset $nRva
      if ($nameOff -ge 0) {
        $dllSpan = Read-CStrSpan $Data $nameOff
        $isWs2 = $dllSpan.Text.ToLowerInvariant() -eq 'ws2_32.dll'
        if ($isWs2) { $ws2Spans.Add($dllSpan) }
        $tVal = if ($intVal -ne 0) { $intVal } else { $iatVal }
        $tRva = if ($rvaMode) { $tVal } elseif ($tVal -ge $imageBase) { $tVal - $imageBase } else { [uint64]0 }
        Add-Imports $dllSpan.Text (Read-Thunks $tRva $isWs2)
      }
      $dimpOff += 32
    }
  }

  return [pscustomobject]@{
    Imports            = $imports
    Ws2Spans           = $ws2Spans
    Machine            = $machine
    IsPe64             = $isPe64
    DllCharacteristics = $dllCharacteristics
  }
}

function Test-Ws2BenignOnly($Imports) {
  $ws2Syms = New-Object System.Collections.Generic.List[string]
  foreach ($dll in $Imports.Keys) {
    if ($dll.ToLowerInvariant() -eq 'ws2_32.dll') {
      foreach ($s in $Imports[$dll]) { $ws2Syms.Add($s) }
    }
  }
  if ($ws2Syms.Count -eq 0) { return $false }
  foreach ($s in $ws2Syms) {
    if (-not $PeWs2BenignAllowed.Contains($s)) { return $false }
  }
  return $true
}

function Test-PeImports($Imports, [string]$Label) {
  $errors = New-Object System.Collections.Generic.List[string]
  foreach ($dll in ($Imports.Keys | Sort-Object)) {
    $low = $dll.ToLowerInvariant()
    $syms = $Imports[$dll]
    if ($PeForbiddenDlls.Contains($low)) {
      $errors.Add("${Label}: forbidden network DLL ``$dll`` imported ($($syms -join ', '))")
    }
    if ($low -eq 'ws2_32.dll') {
      $bad = @($syms | Where-Object { -not $PeWs2BenignAllowed.Contains($_) })
      if ($bad.Count -gt 0) {
        $errors.Add("${Label}: forbidden ws2_32.dll imports: $($bad -join ', ')")
      }
    }
  }
  return $errors
}

function Test-PeHardening($Pe, [string]$Label) {
  $errors = New-Object System.Collections.Generic.List[string]
  $dc = $Pe.DllCharacteristics
  if ($Pe.IsPe64 -and (($dc -band $PeDllCharHighEntropyVa) -eq 0)) {
    $errors.Add("${Label}: missing HIGH_ENTROPY_VA (64-bit ASLR)")
  }
  if (($dc -band $PeDllCharDynamicBase) -eq 0) {
    $errors.Add("${Label}: missing DYNAMIC_BASE (ASLR)")
  }
  if (($dc -band $PeDllCharNxCompat) -eq 0) {
    $errors.Add("${Label}: missing NX_COMPAT (DEP)")
  }
  if ($Pe.Machine -eq $PeMachineAmd64 -and (($dc -band $PeDllCharGuardCf) -eq 0)) {
    $errors.Add("${Label}: missing GUARD_CF (Control Flow Guard)")
  }
  return $errors
}

function Test-BinaryStrings([byte[]]$Data, [string]$Label, $MaskSpans) {
  $errors = New-Object System.Collections.Generic.List[string]
  $buf = $Data
  if ($null -ne $MaskSpans -and $MaskSpans.Count -gt 0) {
    $buf = New-Object byte[] $Data.Length
    [Array]::Copy($Data, $buf, $Data.Length)
    foreach ($sp in $MaskSpans) {
      if ($sp.Start -ge 0 -and $sp.End -le $buf.Length -and $sp.End -gt $sp.Start) {
        [Array]::Clear($buf, $sp.Start, $sp.End - $sp.Start)
      }
    }
  }
  $latin = $Latin1.GetString($buf)
  foreach ($needle in $BinaryForbiddenStrings) {
    if ($latin.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
      $errors.Add("${Label}: forbidden ASCII network string ``$needle`` found")
    }
    $utf16Str = $Latin1.GetString([Text.Encoding]::Unicode.GetBytes($needle))
    if ($latin.IndexOf($utf16Str, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
      $errors.Add("${Label}: forbidden UTF-16LE network string ``$needle`` found")
    }
  }
  return $errors
}

function Test-BinaryFile([string]$Path, [bool]$RequireHardening) {
  $errors = New-Object System.Collections.Generic.List[string]
  if (-not (Test-Path -LiteralPath $Path)) {
    $errors.Add("binary not found: $Path")
    return $errors
  }
  $bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $Path).Path)
  try {
    $pe = Read-PeInfo $bytes
  } catch {
    $errors.Add("${Path}: PE parse failed: $($_.Exception.Message)")
    return $errors
  }
  foreach ($e in (Test-PeImports $pe.Imports $Path)) { $errors.Add($e) }
  if ($RequireHardening) {
    foreach ($e in (Test-PeHardening $pe $Path)) { $errors.Add($e) }
  }
  $mask = if (Test-Ws2BenignOnly $pe.Imports) { $pe.Ws2Spans } else { @() }
  foreach ($e in (Test-BinaryStrings $bytes $Path $mask)) { $errors.Add($e) }
  if ($errors.Count -eq 0) {
    $dllCount = $pe.Imports.Count
    Write-Host "[binary] OK $Path ($dllCount imported DLLs, 0 network imports/strings)"
  }
  return $errors
}

# --- Synthetic PE64 self-tests ------------------------------------------------------------------

function New-SyntheticPe64 {
  param(
    [object[]]$RegularImports = @(),
    [object[]]$DelayImports = @(),
    [byte[]]$ExtraRdata = [byte[]]@(),
    [int]$DllCharacteristics = 0x4160,
    [int]$Machine = 0x8664
  )
  $rdataRva = [uint32]0x1000
  $rdataOff = 0x200
  $rdata = New-Object System.Collections.Generic.List[byte]

  function Align-Rdata {
    while (($rdata.Count % 8) -ne 0) { $rdata.Add(0) }
  }
  function Add-Bytes([byte[]]$B) {
    $pos = $rdata.Count
    foreach ($x in $B) { $rdata.Add($x) }
    return [uint32]($rdataRva + $pos)
  }
  function Add-U64([uint64]$V) {
    $pos = $rdata.Count
    foreach ($x in [BitConverter]::GetBytes($V)) { $rdata.Add($x) }
    return [uint32]($rdataRva + $pos)
  }
  function Add-CStr([string]$S) {
    return Add-Bytes ([Text.Encoding]::ASCII.GetBytes($S + "`0"))
  }

  function Build-ThunkTable([string[]]$Syms) {
    $entries = New-Object System.Collections.Generic.List[uint64]
    foreach ($sym in $Syms) {
      if ($sym.StartsWith('#')) {
        $ord = [uint64][int]$sym.Substring(1)
        $entries.Add(([uint64]1 -shl 63) -bor $ord)
      } else {
        Align-Rdata
        $hint = [byte[]]@(0, 0) + [Text.Encoding]::ASCII.GetBytes($sym + "`0")
        $hintRva = Add-Bytes $hint
        $entries.Add([uint64]$hintRva)
      }
    }
    $entries.Add([uint64]0)
    Align-Rdata
    $tableRva = [uint32]($rdataRva + $rdata.Count)
    foreach ($e in $entries) { [void](Add-U64 $e) }
    return $tableRva
  }

  # Regular import descriptors (index 1)
  $impDirRva = [uint32]0
  $impDirSize = [uint32]0
  if ($RegularImports.Count -gt 0) {
    $descs = New-Object System.Collections.Generic.List[object]
    foreach ($entry in $RegularImports) {
      $dllRva = Add-CStr ([string]$entry.Dll)
      $intRva = Build-ThunkTable ([string[]]$entry.Syms)
      $descs.Add([pscustomobject]@{ DllRva = $dllRva; IntRva = $intRva })
    }
    Align-Rdata
    $impDirRva = [uint32]($rdataRva + $rdata.Count)
    foreach ($d in $descs) {
      $descBytes = New-Object byte[] 20
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.IntRva), 0, $descBytes, 0, 4)
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.DllRva), 0, $descBytes, 12, 4)
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.IntRva), 0, $descBytes, 16, 4)
      [void](Add-Bytes $descBytes)
    }
    [void](Add-Bytes (New-Object byte[] 20))
    $impDirSize = [uint32](($RegularImports.Count + 1) * 20)
  }

  # Delay-import descriptors (index 13, RVA mode attrs=1)
  $dimpDirRva = [uint32]0
  $dimpDirSize = [uint32]0
  if ($DelayImports.Count -gt 0) {
    $ddescs = New-Object System.Collections.Generic.List[object]
    foreach ($entry in $DelayImports) {
      $dllRva = Add-CStr ([string]$entry.Dll)
      $intRva = Build-ThunkTable ([string[]]$entry.Syms)
      $ddescs.Add([pscustomobject]@{ DllRva = $dllRva; IntRva = $intRva })
    }
    Align-Rdata
    $dimpDirRva = [uint32]($rdataRva + $rdata.Count)
    foreach ($d in $ddescs) {
      $descBytes = New-Object byte[] 32
      [Array]::Copy([BitConverter]::GetBytes([uint32]1), 0, $descBytes, 0, 4)
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.DllRva), 0, $descBytes, 4, 4)
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.IntRva), 0, $descBytes, 12, 4)
      [Array]::Copy([BitConverter]::GetBytes([uint32]$d.IntRva), 0, $descBytes, 16, 4)
      [void](Add-Bytes $descBytes)
    }
    [void](Add-Bytes (New-Object byte[] 32))
    $dimpDirSize = [uint32](($DelayImports.Count + 1) * 32)
  }

  if ($ExtraRdata.Length -gt 0) {
    Align-Rdata
    [void](Add-Bytes $ExtraRdata)
  }

  $rdataRawSize = [uint32](([Math]::Ceiling($rdata.Count / 512.0)) * 512)
  if ($rdataRawSize -eq 0) { $rdataRawSize = 512 }
  $img = New-Object byte[] ($rdataOff + $rdataRawSize)

  # DOS header
  $img[0] = 0x4D; $img[1] = 0x5A
  $peOff = 0x40
  [Array]::Copy([BitConverter]::GetBytes([uint32]$peOff), 0, $img, 0x3C, 4)

  # PE signature + COFF header (20 bytes)
  $img[$peOff] = 0x50; $img[$peOff + 1] = 0x45
  $coff = $peOff + 4
  $optSize = 240
  [Array]::Copy([BitConverter]::GetBytes([uint16]$Machine), 0, $img, $coff, 2)
  [Array]::Copy([BitConverter]::GetBytes([uint16]1), 0, $img, $coff + 2, 2)
  [Array]::Copy([BitConverter]::GetBytes([uint16]$optSize), 0, $img, $coff + 16, 2)

  # Optional header (PE32+)
  $opt = $coff + 20
  [Array]::Copy([BitConverter]::GetBytes([uint16]0x20B), 0, $img, $opt, 2)
  [Array]::Copy([BitConverter]::GetBytes([uint64]0x140000000), 0, $img, $opt + 24, 8)
  [Array]::Copy([BitConverter]::GetBytes([uint16]$DllCharacteristics), 0, $img, $opt + 70, 2)
  [Array]::Copy([BitConverter]::GetBytes([uint32]16), 0, $img, $opt + 108, 4)
  $ddOff = $opt + 112
  [Array]::Copy([BitConverter]::GetBytes($impDirRva), 0, $img, $ddOff + 1 * 8, 4)
  [Array]::Copy([BitConverter]::GetBytes($impDirSize), 0, $img, $ddOff + 1 * 8 + 4, 4)
  [Array]::Copy([BitConverter]::GetBytes($dimpDirRva), 0, $img, $ddOff + 13 * 8, 4)
  [Array]::Copy([BitConverter]::GetBytes($dimpDirSize), 0, $img, $ddOff + 13 * 8 + 4, 4)

  # Single .rdata section header (40 bytes)
  $sec = $opt + $optSize
  [Array]::Copy([Text.Encoding]::ASCII.GetBytes('.rdata'), 0, $img, $sec, 6)
  [Array]::Copy([BitConverter]::GetBytes([uint32]$rdata.Count), 0, $img, $sec + 8, 4)
  [Array]::Copy([BitConverter]::GetBytes($rdataRva), 0, $img, $sec + 12, 4)
  [Array]::Copy([BitConverter]::GetBytes($rdataRawSize), 0, $img, $sec + 16, 4)
  [Array]::Copy([BitConverter]::GetBytes([uint32]$rdataOff), 0, $img, $sec + 20, 4)

  if ($rdata.Count -gt 0) {
    [Array]::Copy($rdata.ToArray(), 0, $img, $rdataOff, $rdata.Count)
  }
  return [pscustomobject]@{ Bytes = $img }
}

function Invoke-SelfTest {
  $cases = @(
    @{
      Name   = 'clean PE64 with full hardening'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'KERNEL32.dll'; Syms = @('ExitProcess') })).Bytes
      Expect = $true
    }
    @{
      Name   = 'benign ws2_32.dll!WSACleanup only'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'ws2_32.dll'; Syms = @('WSACleanup') })).Bytes
      Expect = $true
    }
    @{
      Name   = 'regular import ws2_32.dll!connect'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'ws2_32.dll'; Syms = @('connect') })).Bytes
      Expect = $false
    }
    @{
      Name   = 'ordinal import ws2_32.dll!#4 (connect)'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'ws2_32.dll'; Syms = @('#4') })).Bytes
      Expect = $false
    }
    @{
      Name   = 'delay-load import winhttp.dll!WinHttpOpen'
      Blob   = (New-SyntheticPe64 -DelayImports @(@{ Dll = 'winhttp.dll'; Syms = @('WinHttpOpen') })).Bytes
      Expect = $false
    }
    @{
      Name   = 'regular import wininet.dll!InternetOpenW'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'wininet.dll'; Syms = @('InternetOpenW') })).Bytes
      Expect = $false
    }
    @{
      Name   = 'hidden ASCII winhttp.dll string in .rdata'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'KERNEL32.dll'; Syms = @('ExitProcess') }) -ExtraRdata ([Text.Encoding]::ASCII.GetBytes("winhttp.dll`0"))).Bytes
      Expect = $false
    }
    @{
      Name   = 'hidden UTF-16LE \Device\Afd string in .rdata'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'KERNEL32.dll'; Syms = @('ExitProcess') }) -ExtraRdata ([Text.Encoding]::Unicode.GetBytes("\Device\Afd`0"))).Bytes
      Expect = $false
    }
    @{
      Name   = 'benign ws2_32.dll!WSACleanup plus extra ws2_32.dll string in .rdata'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'ws2_32.dll'; Syms = @('WSACleanup') }) -ExtraRdata ([Text.Encoding]::ASCII.GetBytes("ws2_32.dll`0"))).Bytes
      Expect = $false
    }
    @{
      Name   = 'x64 PE missing GUARD_CF'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'KERNEL32.dll'; Syms = @('ExitProcess') }) -DllCharacteristics 0x0160).Bytes
      Expect = $false
    }
    @{
      Name   = 'x64 PE missing NX_COMPAT (DEP)'
      Blob   = (New-SyntheticPe64 -RegularImports @(@{ Dll = 'KERNEL32.dll'; Syms = @('ExitProcess') }) -DllCharacteristics 0x4060).Bytes
      Expect = $false
    }
  )

  $errors = New-Object System.Collections.Generic.List[string]
  foreach ($c in $cases) {
    $pe = Read-PeInfo $c.Blob
    $caseErrs = New-Object System.Collections.Generic.List[string]
    foreach ($e in (Test-PeImports $pe.Imports $c.Name)) { $caseErrs.Add($e) }
    foreach ($e in (Test-PeHardening $pe $c.Name)) { $caseErrs.Add($e) }
    $mask = if (Test-Ws2BenignOnly $pe.Imports) { $pe.Ws2Spans } else { @() }
    foreach ($e in (Test-BinaryStrings $c.Blob $c.Name $mask)) { $caseErrs.Add($e) }
    $passed = ($caseErrs.Count -eq 0)
    if ($passed -ne $c.Expect) {
      $errors.Add("self-test '$($c.Name)' failed: expected pass=$($c.Expect), got pass=$passed ($($caseErrs -join '; '))")
    }
  }
  if ($errors.Count -eq 0) {
    Write-Host "[self-test] $($cases.Count)/$($cases.Count) synthetic PE64 checks passed"
  }
  return $errors
}

# --- Main ---------------------------------------------------------------------------------------

$allErrors = New-Object System.Collections.Generic.List[string]

if ($SelfTest) {
  foreach ($e in (Invoke-SelfTest)) { $allErrors.Add($e) }
}
if ($Deps) {
  $depErrs = Test-Deps
  if ($depErrs.Count -eq 0) {
    Write-Host '[deps] source scan, Windows Cargo.lock allowlists, and dependency scan passed'
  }
  foreach ($e in $depErrs) { $allErrors.Add($e) }
}
foreach ($bin in $Binary) {
  foreach ($e in (Test-BinaryFile $bin (-not $NoHardening))) { $allErrors.Add($e) }
}

if ($allErrors.Count -gt 0) {
  foreach ($err in $allErrors) {
    Write-Host "ERROR: $err" -ForegroundColor Red
  }
  throw "supply-chain check failed with $($allErrors.Count) error(s)"
}
