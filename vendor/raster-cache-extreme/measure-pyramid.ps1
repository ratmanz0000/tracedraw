param(
    [Parameter(Mandatory)][string]$Binary,
    [int[]]$Sides = @(8000,10000,20000),
    [int]$Rounds = 6
)
$ErrorActionPreference = "Stop"
$Binary = (Resolve-Path -LiteralPath $Binary).Path
$checks = @{}
foreach ($side in $Sides) {
    $path = Join-Path ([System.IO.Path]::GetTempPath()) ("trace-pyramid-" + [guid]::NewGuid() + ".png")
    $generator = [System.Diagnostics.ProcessStartInfo]::new()
    $generator.FileName = $Binary
    $generator.Arguments = 'bitmap_tiles::pyramid_bench::pyramid_fixture --exact --ignored'
    $generator.UseShellExecute = $false
    $generator.CreateNoWindow = $true
    $generator.RedirectStandardOutput = $true
    $generator.EnvironmentVariables["TRACEDRAW_MIP_SIDE"] = "$side"
    $generator.EnvironmentVariables["TRACEDRAW_MIP_FIXTURE"] = $path
    $child = [System.Diagnostics.Process]::Start($generator)
    $log = $child.StandardOutput.ReadToEnd()
    $child.WaitForExit()
    if ($child.ExitCode -ne 0 -or !(Test-Path -LiteralPath $path)) { throw $log }
    $child.Dispose()
    try {
    for ($round = 1; $round -le $Rounds; $round++) {
        $policies = switch (($round - 1) % 6) {
            0 { 0,1,2 }
            1 { 1,2,0 }
            2 { 2,0,1 }
            3 { 2,1,0 }
            4 { 1,0,2 }
            5 { 0,2,1 }
        }
        foreach ($policy in $policies) {
            $info = [System.Diagnostics.ProcessStartInfo]::new()
            $info.FileName = $Binary
            $info.Arguments = 'bitmap_tiles::pyramid_bench::pyramid_trace --exact --ignored --nocapture'
            $info.UseShellExecute = $false
            $info.CreateNoWindow = $true
            $info.RedirectStandardOutput = $true
            $info.RedirectStandardError = $true
            $info.EnvironmentVariables["TRACEDRAW_BITMAP_PYRAMID"] = "$policy"
            $info.EnvironmentVariables["TRACEDRAW_MIP_SIDE"] = "$side"
            $info.EnvironmentVariables["TRACEDRAW_MIP_FIXTURE"] = $path
            $info.EnvironmentVariables["TRACEDRAW_BITMAP_TILES"] = '1'
            $process = [System.Diagnostics.Process]::Start($info)
            $output = $process.StandardOutput.ReadToEndAsync()
            $errors = $process.StandardError.ReadToEndAsync()
            $peak = 0L
            while (!$process.WaitForExit(20)) {
                $process.Refresh()
                try {
                    $peak = [Math]::Max($peak, $process.PeakWorkingSet64)
                } catch {
                    if (!$process.HasExited) { throw }
                }
            }
            $code = $process.ExitCode
            $process.Dispose()
            if ($code -ne 0 -or !$peak -or $output.Result -notmatch '(?m)^MIP (\d+) (\d+) (\d+) (\d+) (\d+) (\d+) (\d+) .*pyramid_levels: (\d+)') {
                throw ($output.Result + $errors.Result)
            }
            if ($checks.ContainsKey($side) -and $checks[$side] -ne $Matches[7]) { throw "Pixel mismatch for $side" }
            $checks[$side] = $Matches[7]
            if ([int]$Matches[8] -ne 2 * [Math]::Min(1, $policy)) { throw "Unexpected pyramid depth" }
            [pscustomobject]@{
                Side=$side
                InputBytes=(Get-Item -LiteralPath $path).Length
                Round=$round
                Pyramid=$policy
                FirstUs=$Matches[2]
                ColdUs=$Matches[3]
                ZoomUs=([long]$Matches[4] - [long]$Matches[3])
                TotalUs=$Matches[4]
                Inflations=$Matches[5]
                DiskBytes=$Matches[6]
                Checksum=$Matches[7]
                PeakBytes=$peak
            }
        }
    }
    } finally {
        Remove-Item -LiteralPath $path
    }
}
