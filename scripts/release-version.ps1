# Reads the workspace version from Cargo.toml and reports whether GitHub already
# has a release for its vX.Y.Z tag. Used by CI (.github/workflows/ci.yml); writes
# `version`, `pre` and `exists` to $GITHUB_OUTPUT. Needs GH_TOKEN and
# GITHUB_REPOSITORY. Only a 404 means "unreleased"; any other API error throws.

$ErrorActionPreference = 'Stop'

$cargoToml = Join-Path (Split-Path -Parent $PSScriptRoot) 'Cargo.toml'
$m = @(Select-String -Path $cargoToml -Pattern '^version = "([^"]+)"$')
if ($m.Count -ne 1) { throw 'Expected one workspace version in Cargo.toml' }
$v = $m.Matches[0].Groups[1].Value

$headers = @{
    Authorization          = "Bearer $env:GH_TOKEN"
    Accept                 = 'application/vnd.github+json'
    'X-GitHub-Api-Version' = '2022-11-28'
}
try {
    $null = Invoke-RestMethod -Uri "https://api.github.com/repos/$env:GITHUB_REPOSITORY/releases/tags/v$v" -Headers $headers
    $exists = 'true'
}
catch {
    if ([int]$_.Exception.Response.StatusCode -ne 404) { throw }
    $exists = 'false'
}

Write-Host "Version v$v already released: $exists"
"version=$v" >> $env:GITHUB_OUTPUT
"pre=$(if ($v.Contains('-')) { 'true' } else { 'false' })" >> $env:GITHUB_OUTPUT
"exists=$exists" >> $env:GITHUB_OUTPUT
