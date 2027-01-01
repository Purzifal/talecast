# Makes a release: builds, zips and signs it. Publishes nothing: upload the three files to GitHub by hand.
#   release.ps1            makes the zip, SHA256SUMS and SHA256SUMS.sig in dist\<version>
#   release.ps1 -NewKey    makes the release key, once. The private half never goes near Git or GitHub.
param([switch]$NewKey, [switch]$Again, [string]$KeyFile = "$HOME\TalecastReleaseKey\release-key.xml")
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$publicFile = "$PSScriptRoot\src\update-key.txt"
$format = [Security.Cryptography.CngKeyBlobFormat]::GenericPublicBlob

if ($NewKey) {
    if ((Test-Path $KeyFile) -or (Test-Path $publicFile)) { throw 'There already is a key. A new one would stop every installed copy from accepting updates.' }
    $rsa = [Security.Cryptography.RSACng]::new(3072)
    New-Item -ItemType Directory -Force (Split-Path $KeyFile) | Out-Null
    [IO.File]::WriteAllText($KeyFile, $rsa.ToXmlString($true))
    [IO.File]::WriteAllText($publicFile, [Convert]::ToBase64String($rsa.Key.Export($format)) + "`n")
    "Private key: $KeyFile`nKeep a copy in a password manager. Without it, no update can be made that installed copies accept."
    return
}

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
# The tag, if it is there already, must be this very commit.
foreach ($tag in git tag -l $version "v$version") {
    if ((git rev-list -n 1 $tag) -ne (git rev-parse HEAD)) { throw "Tag $tag belongs to another commit. Raise the version in Cargo.toml." }
}
if (git status --porcelain --untracked-files=no) { Write-Warning 'There are changes that are not committed. They are in this zip.' }
& "$PSScriptRoot\build.ps1" -Again:$Again
$out = "$PSScriptRoot\dist\$version"

$zip = "Talecast-$version.zip"
$sums = [Text.Encoding]::ASCII.GetBytes("$((Get-FileHash "$out\$zip" -Algorithm SHA256).Hash.ToLower())  $zip`n")
[IO.File]::WriteAllBytes("$out\SHA256SUMS", $sums)
$sha = [Security.Cryptography.HashAlgorithmName]::SHA256
$padding = [Security.Cryptography.RSASignaturePadding]::Pkcs1
$rsa = [Security.Cryptography.RSACng]::new()
$rsa.FromXmlString([IO.File]::ReadAllText($KeyFile))
$signature = $rsa.SignData($sums, $sha, $padding)
# Checked with the key that is built into the program, so that a mix-up shows here and not on other people's PCs.
$public = [Security.Cryptography.RSACng]::new([Security.Cryptography.CngKey]::Import([Convert]::FromBase64String([IO.File]::ReadAllText($publicFile)), $format))
if (-not $public.VerifyData($sums, $signature, $sha, $padding)) { throw 'The release key does not belong to update-key.txt.' }
[IO.File]::WriteAllText("$out\SHA256SUMS.sig", [Convert]::ToBase64String($signature) + "`n")
"Ready for the release with tag ${version}: $zip, SHA256SUMS and SHA256SUMS.sig in $out"
[Text.Encoding]::ASCII.GetString($sums)
