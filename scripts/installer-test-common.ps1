# Pure selection shared with isolated fixtures; this file never installs a package.
function Select-AirFlashInstallerPredecessor {
    param([AllowEmptyCollection()][object[]]$Releases, [Parameter(Mandatory)][Version]$CurrentVersion)
    $candidates = foreach ($release in $Releases) {
        if ($null -eq $release) { continue }
        $tagProperty = $release.PSObject.Properties['tag_name']
        $draftProperty = $release.PSObject.Properties['draft']
        $previewProperty = $release.PSObject.Properties['prerelease']
        if ($null -eq $tagProperty -or $tagProperty.Value -isnot [string]) { continue }
        if ($null -eq $draftProperty -or $draftProperty.Value -isnot [bool] -or $draftProperty.Value) { continue }
        if ($null -eq $previewProperty -or $previewProperty.Value -isnot [bool] -or $previewProperty.Value) { continue }
        $match = [regex]::Match($tagProperty.Value, '\Av((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))\z')
        if (-not $match.Success) { continue }
        [Version]$version = $null
        if ([Version]::TryParse($match.Groups[1].Value, [ref]$version) -and $version -lt $CurrentVersion) {
            [pscustomobject]@{ Release = $release; Version = $version }
        }
    }
    $selected = $candidates | Sort-Object Version -Descending | Select-Object -First 1
    if ($null -ne $selected) { $selected.Release }
}

function Select-AirFlashPreviewPredecessor {
    param([AllowEmptyCollection()][object[]]$Releases, [Parameter(Mandatory)][Version]$CurrentVersion)
    $candidates = foreach ($release in $Releases) {
        if ($null -eq $release) { continue }
        $tagProperty = $release.PSObject.Properties['tag_name']
        $draftProperty = $release.PSObject.Properties['draft']
        $previewProperty = $release.PSObject.Properties['prerelease']
        if ($null -eq $tagProperty -or $tagProperty.Value -isnot [string]) { continue }
        if ($null -eq $draftProperty -or $draftProperty.Value -isnot [bool] -or $draftProperty.Value) { continue }
        if ($null -eq $previewProperty -or $previewProperty.Value -isnot [bool] -or -not $previewProperty.Value) { continue }
        # A portable-only preview cannot exercise an MSI upgrade. Older fixtures
        # and minimal API records may have no asset inventory.
        $assets = $release.PSObject.Properties['assets']
        if ($null -ne $assets) {
            $installers = @($assets.Value | Where-Object {
                $null -ne $_ -and $_.PSObject.Properties['name'] -and $_.name -is [string] -and $_.name -clike 'AirFlash*.msi'
            })
            if ($installers.Count -ne 1) { continue }
        }
        $match = [regex]::Match($tagProperty.Value, '\Av((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))-rc\.([1-9][0-9]*)\z')
        if (-not $match.Success) { continue }
        [Version]$version = $null
        if ([Version]::TryParse($match.Groups[1].Value, [ref]$version) -and $version -lt $CurrentVersion) {
            [pscustomobject]@{ Release = $release; Version = $version; Sequence = [bigint]$match.Groups[2].Value }
        }
    }
    # MSI only compares the numeric triple. Never upgrade within the same triple.
    $top = @($candidates | Sort-Object Version, Sequence -Descending | Select-Object -First 2)
    if ($top.Count -eq 1 -or ($top.Count -eq 2 -and $top[0].Release.tag_name -cne $top[1].Release.tag_name)) {
        $top[0].Release
    }
}

# Resolve only synthetic upgrade fixtures; never relax the package's downgrade rules.
function Get-AirFlashInstallerFixtureVersion {
    param([Parameter(Mandatory)][Version]$CurrentVersion)
    if ($CurrentVersion.Build -lt 0 -or $CurrentVersion.Revision -ne -1 -or
        $CurrentVersion.Major -gt 255 -or $CurrentVersion.Minor -gt 255 -or $CurrentVersion.Build -gt 65535) {
        throw 'Current MSI version must contain three components within MSI limits.'
    }
    [Version]$preferred = '0.2.3'
    if ($preferred -lt $CurrentVersion) { return $preferred }
    if ($CurrentVersion.Build -gt 0) {
        return [Version]::new($CurrentVersion.Major, $CurrentVersion.Minor, ($CurrentVersion.Build - 1))
    }
    if ($CurrentVersion.Minor -gt 0) {
        return [Version]::new($CurrentVersion.Major, ($CurrentVersion.Minor - 1), 65535)
    }
    if ($CurrentVersion.Major -gt 0) {
        return [Version]::new(($CurrentVersion.Major - 1), 255, 65535)
    }
    throw 'No strictly lower MSI version exists for 0.0.0; cannot run an upgrade lifecycle fixture.'
}
