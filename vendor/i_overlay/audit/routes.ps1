# Run from vendor/i_overlay. Each executable uses the same audit/main.rs.
param([string]$Root = '../../target/io-stage', [switch]$Large, [switch]$Paired, [switch]$Recheck, [switch]$Hierarchy)
$ErrorActionPreference = 'Stop'
$versions = '901','adaptive','local','direction','native','axis','wide','filter','compact'
$out = if ($Large) {'audit/routes-large.csv'} elseif ($Paired) {'audit/routes-paired.csv'} elseif ($Recheck) {'audit/routes-repeat.csv'} else {'audit/routes.csv'}
if ($Hierarchy) {
    $versions += 'levels','budget','hybrid'
    $out = if ($Paired) {'audit/hierarchy-paired.csv'} else {'audit/hierarchy.csv'}
}
'version,round,peak_bytes,layout,edges,requested,engine,min_ms,median_ms,max_ms' | Set-Content $out -Encoding ascii
function Measure-OverlayCase($version, $round, $kind, $edges, $mode, $repetitions) {
    $p = [Diagnostics.Process]::new()
    try {
        $p.StartInfo.FileName = (Resolve-Path "$Root/$version.exe").Path
        $p.StartInfo.Arguments = "tree-frag $kind $edges $repetitions $mode"
        $p.StartInfo.UseShellExecute = $false
        $p.StartInfo.RedirectStandardOutput = $true
        $p.StartInfo.CreateNoWindow = $true
        [void]$p.Start()
        $peak = 0L
        while (!$p.WaitForExit(2)) {
            try {
                $p.Refresh()
                $peak = [Math]::Max($peak, $p.PeakWorkingSet64)
            } catch [InvalidOperationException] {
                if (!$p.HasExited) { throw }
            }
        }
        $result = $p.StandardOutput.ReadToEnd().Trim().Split([char]10)
        if ($p.ExitCode -ne 0 -or $result.Count -ne 2 -or $peak -le 0) {
            throw "$version $kind $edges $mode failed"
        }
        "$version,$round,$peak,$($result[1])" | Add-Content $out -Encoding ascii
    } finally {
        $p.Dispose()
    }
}
if ($Hierarchy -and !$Paired) {
    foreach ($kind in 'long','dense','mixed','angled','steep','line','medium') {
        foreach ($v in $versions) {
            $reps = if ($kind -eq 'long') {1} else {3}
            foreach ($m in 1,2,5,6) { Measure-OverlayCase $v 0 $kind 100000 $m $reps }
        }
        "$kind 100000"
    }
    $focus = 'compact','levels','budget','hybrid'
    foreach ($round in 1..4) {
        foreach ($i in 0..3) {
            $v = $focus[($round+$i)%4]
            foreach ($m in 1,2,5,6) {
                Measure-OverlayCase $v $round long 100000 $m 1
                foreach ($k in 'mixed','dense','angled') {
                    Measure-OverlayCase $v $round $k 100000 $m 3
                }
            }
        }
        "repeat $round"
    }
    foreach ($n in 1000000,5000000) {
        foreach ($kind in 'dense','mixed','long') {
            foreach ($v in $versions) {
                if ($kind -eq 'long' -and $v -notin $focus) { continue }
                foreach ($m in 3,7) { Measure-OverlayCase $v 0 $kind $n $m 1 }
            }
            "$kind $n"
        }
    }
    return
}
if ($Paired) {
    $names = 'axis','compact'
    $layouts = 'dense','mixed'
    if ($Hierarchy) {
        $names = 'compact','hybrid'
        $layouts += 'long'
    }
    foreach ($n in 1000000,5000000) {
        foreach ($k in $layouts) {
            foreach ($round in 0..3) {
                foreach ($i in 0..1) {
                    $v = $names[($i+$round)%2]
                    foreach ($m in 3,7) { Measure-OverlayCase $v $round $k $n $m 1 }
                }
            }
        }
    }
    return
}
if ($Recheck) {
    $names = 'axis','compact','wide'
    foreach ($round in 0..2) {
        foreach ($i in 0..2) {
            $v = $names[($i+$round)%3]
            foreach ($m in 2,6) { Measure-OverlayCase $v $round long 100000 $m 3 }
            if ($v -ne 'wide') {
                foreach ($m in 1,5) { Measure-OverlayCase $v $round long 100000 $m 1 }
                Measure-OverlayCase $v $round dense 1000000 7 1
            }
        }
    }
    return
}
if ($Large) {
    foreach ($n in 1000000,5000000) {
        foreach ($kind in 'dense','mixed','long') {
            foreach ($v in $versions) {
                if ($kind -eq 'long' -and $v -ne 'compact') { continue }
                foreach ($mode in 3,7) { Measure-OverlayCase $v 0 $kind $n $mode 1 }
            }
            "$n $kind"
        }
    }
    return
}
foreach ($n in 20000,100000,32768,32776) {
    foreach ($kind in 'dense','long','mixed','angled','steep','line','medium') {
        if (($n -eq 32768 -or $n -eq 32776) -and $kind -ne 'long') { continue }
        $rounds = if ($n -eq 20000) {3} else {1}
        $reps = if ($kind -eq 'long' -and $n -eq 100000) {1} else {3}
        for ($round = 0; $round -lt $rounds; $round++) {
            for ($i = 0; $i -lt $versions.Count; $i++) {
                $v = $versions[($i + 4*$round) % $versions.Count]
                foreach ($mode in 1,2,5,6) {
                    Measure-OverlayCase $v $round $kind $n $mode $reps
                }
            }
        }
        "$kind $n"
    }
}
