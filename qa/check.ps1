[CmdletBinding(PositionalBinding = $false)]
param([switch]$Built)

$entry = Join-Path $PSScriptRoot 'check.cmd'
if ($Built) {
    & $entry -Built
} else {
    & $entry
}
exit $LASTEXITCODE
