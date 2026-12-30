# Installs Freeway on Windows: downloads the latest release, checks it against
# the release's checksums, and puts the one program in place.
#
#   irm https://raw.githubusercontent.com/erickjvazquez-dev/freeway/main/install.ps1 | iex
#
# $env:FREEWAY_VERSION = 'v0.1.0'   installs that release instead of the latest
# $env:FREEWAY_INSTALL_DIR = '...'  puts it there (default %LOCALAPPDATA%\Programs\freeway)
# $env:FREEWAY_RELEASE_URL = '...'  takes the files from another address

function Install-Freeway {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
  $releases = 'https://github.com/erickjvazquez-dev/freeway/releases'
  if ($env:FREEWAY_RELEASE_URL) { $from = $env:FREEWAY_RELEASE_URL }
  elseif ($env:FREEWAY_VERSION) { $from = "$releases/download/$env:FREEWAY_VERSION" }
  else { $from = "$releases/latest/download" }
  $dir = $env:FREEWAY_INSTALL_DIR
  if (-not $dir) { $dir = Join-Path $env:LOCALAPPDATA 'Programs\freeway' }

  $file = 'freeway-x86_64-windows.zip'
  $work = Join-Path ([IO.Path]::GetTempPath()) ('freeway-' + [Guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory -Path $work | Out-Null
  try {
    Write-Host "Downloading $from/$file"
    Invoke-WebRequest -UseBasicParsing -Uri "$from/$file" -OutFile (Join-Path $work $file)
    Invoke-WebRequest -UseBasicParsing -Uri "$from/SHA256SUMS" -OutFile (Join-Path $work 'SHA256SUMS')
    $want = Get-Content (Join-Path $work 'SHA256SUMS') | ForEach-Object { $p = $_ -split '\s+'; if ($p[1] -eq $file) { $p[0] } } | Select-Object -First 1
    $have = (Get-FileHash -Algorithm SHA256 (Join-Path $work $file)).Hash
    if (-not $want) { throw "freeway: the checksums do not list $file; nothing was installed" }
    if ($want -ne $have) { throw 'freeway: the download does not match its checksum; nothing was installed' }

    Expand-Archive -Path (Join-Path $work $file) -DestinationPath $work
    $new = Join-Path $work 'freeway.exe'
    $version = & $new --version
    if ($LASTEXITCODE -ne 0) { throw 'freeway: the program does not run on this system; nothing was installed' }
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $exe = Join-Path $dir 'freeway.exe'; $old = Join-Path $dir 'freeway-old.exe'
    # Windows does not let a running program be replaced, but it can be renamed.
    if (Test-Path $exe) {
      if (Test-Path $old) { Remove-Item -Force $old }
      Move-Item $exe $old
    }
    try { Copy-Item $new $exe } catch { if (Test-Path $old) { Move-Item -Force $old $exe }; throw }
    # Still there if a server is running from it; the next install removes it.
    if (Test-Path $old) { Remove-Item -Force $old -ErrorAction SilentlyContinue }
    Write-Host "Installed $version in $exe"
    if (($env:PATH -split ';') -contains $dir) { Write-Host 'Start it with: freeway server' }
    else { Write-Host "$dir is not in your PATH. Add it, or start it with: & '$exe' server" }
  } finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
  }
}

Install-Freeway
