# TermPocket - Windows helper bootstrap.
#
# Started by winhelper.js as:
#   powershell.exe -NoProfile -NonInteractive -NoLogo -ExecutionPolicy Bypass -File winhelper.ps1
# Compiles winhelper.cs in memory (Add-Type; no .exe is produced) and hands stdin/stdout to the C#
# JSON-line loop. PowerShell only bootstraps; all request handling happens in C#.
# On a startup failure a single line {"fatal":"..."} is written to stdout and the process exits 1.

$ErrorActionPreference = 'Stop'

function Write-Fatal([string]$message) {
    $json = '{"fatal":' + (ConvertTo-Json -Compress -InputObject $message) + '}'
    [Console]::Out.WriteLine($json)
    [Console]::Out.Flush()
    [Environment]::Exit(1)
}

# [System.IO.Path]::Combine, not Join-Path: Join-Path resolves a PowerShell drive and fails on a
# \\?\ folder ("the value of argument "drive" is null").
try {
    $source = [System.IO.File]::ReadAllText([System.IO.Path]::Combine($PSScriptRoot, 'winhelper.cs'), [System.Text.Encoding]::UTF8)
}
catch {
    Write-Fatal ("helper source unreadable: " + ($_.Exception.Message -replace '\s+', ' '))
}

try {
    Add-Type -TypeDefinition $source -Language CSharp -ReferencedAssemblies @(
        'System.Drawing',
        'System.Windows.Forms',
        'System.Web.Extensions'
    )
}
catch {
    Write-Fatal ("helper compile failed: " + ($_.Exception.Message -replace '\s+', ' '))
}

try {
    $code = [TermPocket.WinHelper]::Run()
}
catch {
    Write-Fatal ("helper crashed: " + $_.Exception.ToString())
}
[Environment]::Exit($code)
