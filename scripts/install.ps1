# Installs Polyph from a GitHub release for the current Windows user.
#
#   irm https://raw.githubusercontent.com/ProjectDEV-git/Polyph/Main/scripts/install.ps1 | iex
#
# Settings (environment): POLYPH_VERSION (a tag, default the latest release),
# POLYPH_PREFIX (default %LOCALAPPDATA%\Programs\Polyph), POLYPH_REPO,
# POLYPH_INSTALL_BASE (a URL holding the archives and SHA256SUMS).
$ErrorActionPreference = 'Stop'

$Repo = if ($env:POLYPH_REPO) { $env:POLYPH_REPO } else { 'ProjectDEV-git/Polyph' }
$Version = if ($env:POLYPH_VERSION) { $env:POLYPH_VERSION } else { 'latest' }
$Prefix = if ($env:POLYPH_PREFIX) { $env:POLYPH_PREFIX } else { Join-Path $env:LOCALAPPDATA 'Programs\Polyph' }

$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
  'AMD64' { 'x86_64' }
  default { throw "Polyph has no Windows build for $($env:PROCESSOR_ARCHITECTURE); build from source instead." }
}
$target = "$arch-pc-windows-msvc"

if ($env:POLYPH_INSTALL_BASE) {
  $base = $env:POLYPH_INSTALL_BASE
  if ($base -like 'http://*') {
    Write-Warning "$base is not encrypted, so the network can change both the files and their checksums. Use an https:// address."
  }
} else {
  if ($Version -eq 'latest') {
    $rel = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ 'User-Agent' = 'polyph-install' }
    $Version = $rel.tag_name
  }
  $base = "https://github.com/$Repo/releases/download/$Version"
}

# Everything is unpacked inside the prefix, so putting it in place is renames only.
$tmp = Join-Path $Prefix (".polyph-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
  $sums = Join-Path $tmp 'SHA256SUMS'
  Invoke-WebRequest "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing
  $line = Get-Content $sums | Where-Object { $_ -match "\s(polyph-.*-$([regex]::Escape($target))\.zip)$" } | Select-Object -First 1
  if (-not $line) { throw "This release has no build for $target." }
  $want, $archive = ($line -split '\s+', 2)
  Write-Host "Downloading $archive"
  $zip = Join-Path $tmp $archive
  Invoke-WebRequest "$base/$archive" -OutFile $zip -UseBasicParsing
  $got = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
  if ($got -ne $want.ToLower()) { throw "Checksum mismatch for $archive (expected $want, got $got)." }

  Expand-Archive $zip -DestinationPath $tmp
  $src = Join-Path $tmp ($archive -replace '\.zip$', '')
  $old = Join-Path $tmp 'old'
  $failed = Join-Path $tmp 'failed'
  foreach ($d in $Prefix, $old, $failed) {
    New-Item -ItemType Directory -Force -Path (Join-Path $d 'bin'), (Join-Path $d 'share') | Out-Null
  }
  $files = 'bin/polyph.exe', 'bin/polyph-relay.exe', 'share/polyph'
  foreach ($f in $files) {
    if (-not (Test-Path (Join-Path $src $f))) { throw "The archive has no $f." }
  }
  # Windows can rename a running program, not replace it. The old files stay in
  # $tmp until every new one is in place, and go back if one cannot be replaced.
  $moved = @()
  $placed = @()
  try {
    foreach ($f in $files) {
      if (Test-Path (Join-Path $Prefix $f)) {
        Move-Item (Join-Path $Prefix $f) (Join-Path $old $f)
        $moved += $f
      }
      Move-Item (Join-Path $src $f) (Join-Path $Prefix $f)
      $placed += $f
    }
  } catch {
    $why = $_.Exception.Message
    foreach ($f in $placed) { Move-Item (Join-Path $Prefix $f) (Join-Path $failed $f) }
    foreach ($f in $moved) { Move-Item (Join-Path $old $f) (Join-Path $Prefix $f) }
    throw "The new files could not be put in place, so nothing was changed: $why"
  }

  $bin = Join-Path $Prefix 'bin'
  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  if (-not (($userPath -split ';') -contains $bin)) {
    [Environment]::SetEnvironmentVariable('Path', ("$userPath".TrimEnd(';') + ";$bin"), 'User')
    Write-Host "Added $bin to your PATH; open a new terminal to use it."
  }
  Write-Host ("Installed " + (& (Join-Path $bin 'polyph.exe') --version) + " to $bin")
  Write-Host "Later: polyph update to update, polyph uninstall to remove."
} finally {
  Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
