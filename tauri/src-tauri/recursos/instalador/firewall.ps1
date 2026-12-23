param(
    [switch]$Remover
)

$env:PSModulePath = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules"
$ErrorActionPreference = 'Stop'
Import-Module "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\NetSecurity\NetSecurity.psd1" -ErrorAction Stop

$Grupo = 'Haxys Flow - agente isolado'

# SIDs deterministicos derivados de HaxysFlow.Agente.1 .. HaxysFlow.Agente.6
# (DeriveAppContainerSidFromAppContainerName). Conferidos por sids_do_agente.rs.
$Sids = @(
    'S-1-15-2-2161703272-637609587-2657860022-3694716476-2407013373-453672763-1338619998'
    'S-1-15-2-1064565724-1440494803-3131686316-3218344868-1725980656-3188042512-2538040608'
    'S-1-15-2-1072111598-58408211-1763189605-1844552466-1282441704-4166799375-3173903218'
    'S-1-15-2-3387554059-3963959531-69335369-3739126082-1935155490-1510691949-9989088'
    'S-1-15-2-2206560660-355324228-455604637-2197380177-358544823-3048129453-76498340'
    'S-1-15-2-1769173200-4045454108-380269193-1146106582-2069606126-938530903-446008384'
)

$EnderecosLocais = @(
    '10.0.0.0/8'
    '172.16.0.0/12'
    '192.168.0.0/16'
    '169.254.0.0/16'
    '100.64.0.0/10'
    '224.0.0.0/4'
    'fc00::/7'
    'fe80::/10'
    'ff00::/8'
)

if ($Remover) {
    Get-NetFirewallRule -Group $Grupo -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction Stop
    exit 0
}

function Set-OrCreateFirewallRule {
    param(
        [string]$RuleName,
        [string]$Sid,
        [string[]]$RemoteAddress
    )

    $params = @{
        Direction     = 'Outbound'
        Action        = 'Block'
        Profile       = 'Any'
        Package       = $Sid
        RemoteAddress = $RemoteAddress
    }
    if (Get-NetFirewallRule -Name $RuleName -ErrorAction SilentlyContinue) {
        Set-NetFirewallRule -Name $RuleName -NewDisplayName $Grupo -Enabled True @params -ErrorAction Stop
    } else {
        New-NetFirewallRule -Name $RuleName -DisplayName $Grupo -Group $Grupo @params -ErrorAction Stop | Out-Null
    }
}

for ($i = 0; $i -lt $Sids.Count; $i++) {
    $NomeRegra = "HaxysFlow-Agente-$($i + 1)"
    $Sid = $Sids[$i]
    try {
        Set-OrCreateFirewallRule -RuleName $NomeRegra -Sid $Sid -RemoteAddress ($EnderecosLocais + 'LocalSubnet')
        Remove-NetFirewallRule -Name "$NomeRegra-LocalSubnet" -ErrorAction SilentlyContinue
    } catch {
        Set-OrCreateFirewallRule -RuleName $NomeRegra -Sid $Sid -RemoteAddress $EnderecosLocais
        Set-OrCreateFirewallRule -RuleName "$NomeRegra-LocalSubnet" -Sid $Sid -RemoteAddress 'LocalSubnet'
    }
}

Get-NetFirewallRule -Group $Grupo -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -notmatch '^HaxysFlow-Agente-[1-6](-LocalSubnet)?$' } |
    Remove-NetFirewallRule -ErrorAction Stop
