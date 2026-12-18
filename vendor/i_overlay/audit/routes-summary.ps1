param([switch]$Hierarchy)
$ci=[cultureinfo]::InvariantCulture
function Get-MidValue([double[]] $values) {
    [array]::Sort($values)
    $half=$values.Length -shr 1
    return ($values[$half]+$values[$values.Length-1-$half])/2
}
$out = if ($Hierarchy) {'audit/hierarchy-summary.csv'} else {'audit/routes-summary.csv'}
$seriesNames = if ($Hierarchy) {'hierarchy','hierarchy-paired'} else {'routes','routes-large','routes-repeat','routes-paired'}
'series,layout,edges,solver,engine,version,ms,peak_MiB'|Set-Content $out -Encoding ascii
foreach($series in $seriesNames){
    if(!(Test-Path "audit/$series.csv")){continue}
    $result=foreach($g in (Import-Csv "audit/$series.csv" | Group-Object layout,edges,requested,engine,version)){
        $p=$g.Group[0]
        $t=(Get-MidValue $g.Group.median_ms).ToString('F4',$ci)
        $mem=((Get-MidValue $g.Group.peak_bytes)/1MB).ToString('F2',$ci)
        "$series,$($p.layout),$($p.edges),$($p.requested),$($p.engine),$($p.version),$t,$mem"
    }
    $result|Add-Content $out -Encoding ascii
}
