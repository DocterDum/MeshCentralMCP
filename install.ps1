# Installs meshcentral-mcp on Windows: downloads the latest release, checks its
# SHA-256 against the release's SHA256SUMS, runs `meshcentral-mcp install` with
# any arguments given here, then deletes the download.
#
#   irm https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.ps1))) --https --add-to-claude

& {
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$repo = 'DocterDum/MeshCentralMCP'
$asset = 'meshcentral-mcp-x86_64-pc-windows-msvc.exe'
$base = "https://github.com/$repo/releases/latest/download"
$installArgs = @($args)

$dir = Join-Path ([IO.Path]::GetTempPath()) ('meshcentral-mcp-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $dir | Out-Null
try {
    $exe = Join-Path $dir 'meshcentral-mcp.exe'
    $sums = Join-Path $dir 'SHA256SUMS'
    Write-Host "Downloading $asset..."
    Invoke-WebRequest "$base/$asset" -OutFile $exe -UseBasicParsing
    Invoke-WebRequest "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing

    $expected = Get-Content $sums | ForEach-Object {
        $f = $_ -split '\s+', 2
        if ($f.Count -eq 2 -and $f[1].Trim() -eq $asset) { $f[0].ToLower() }
    } | Select-Object -First 1
    if (-not $expected) { throw "SHA256SUMS has no entry for $asset" }
    $actual = (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $expected) { throw "$asset does not match SHA256SUMS: not installing" }

    & $exe install @installArgs
    if ($LASTEXITCODE -ne 0) { throw "meshcentral-mcp install failed (exit $LASTEXITCODE)" }
}
finally {
    Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
}
} @args
