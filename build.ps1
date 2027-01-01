# Makes a release in dist\<version>. It never replaces one that is already there, unless you add -Again.
#   build.ps1         a small one. It offers to download the engine and models when first opened.
#   build.ps1 -Full   a complete one that is ready to use, with the engine and models inside (about 8 GB).
param([switch]$Full, [switch]$Again)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
$out = "dist\$version"
if ((Test-Path $out) -and -not $Again) { throw "$out is already there. Raise the version in Cargo.toml, or add -Again to replace it." }

# Rust puts the paths of source files in the program. Leave out the name of whoever builds it.
$packages = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$before = $env:CARGO_ENCODED_RUSTFLAGS
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$packages=cargo", "--remap-path-prefix=$PSScriptRoot=talecast", '-Clink-arg=/PDBALTPATH:%_PDB%') -join [char]0x1f
cargo build --release --locked
$env:CARGO_ENCODED_RUSTFLAGS = $before
if ($LASTEXITCODE -ne 0) { throw 'The program could not be built.' }
$built = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }

# Start clean, so that nothing personal or out of date is left in it.
if (Test-Path $out) { Remove-Item $out -Recurse -Force }
$to = "$out\Talecast"
New-Item -ItemType Directory "$to\worker", "$to\engine" | Out-Null
Copy-Item "$built\release\talecast.exe" "$to\Talecast.exe"
Copy-Item README.md, LICENSE, downloads.json, tools\settings.json $to
Copy-Item worker\*.py "$to\worker"
Copy-Item engine\voxcpm-src "$to\engine" -Recurse

if ($Full) {
    foreach ($folder in 'engine', 'models') {
        if (-not (Test-Path $folder)) { throw "The $folder folder is missing. Open Talecast and choose Download first." }
        robocopy $folder "$to\$folder" /E /MT:16 /NFL /NDL /NJH /NJS /NP | Out-Null
        if ($LASTEXITCODE -ge 8) { throw "The $folder folder could not be copied." }
    }
    $global:LASTEXITCODE = 0
    Write-Host "Finished: $to is ready to use."
} else {
    Get-ChildItem $to -Recurse -Directory -Filter __pycache__ | Remove-Item -Recurse -Force
    # Added one by one, because Windows PowerShell writes folder names in a way that Linux does not understand.
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $from = (Resolve-Path $out).Path
    $archive = [IO.Compression.ZipFile]::Open("$from\Talecast-$version.zip", 'Create')
    try {
        Get-ChildItem $to -Recurse -File | ForEach-Object {
            $name = $_.FullName.Substring($from.Length + 1).Replace('\', '/')
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $_.FullName, $name)
        }
    } finally { $archive.Dispose() }
    Remove-Item $to -Recurse -Force # the zip is all that is needed
    Write-Host "Finished: $out\Talecast-$version.zip"
}
