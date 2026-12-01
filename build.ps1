param(
    [string]$Ref = "main",
    [switch]$Lite,
    [switch]$Local
)

$ErrorActionPreference = "Stop"

$REPO = "syedinsaf/otaripper"
$ZIP_URL = "https://github.com/$REPO/archive/$Ref.zip"

$BASE_DIR = if ($PSScriptRoot) { $PSScriptRoot } else { $PWD.Path }
$WORKDIR = Join-Path $BASE_DIR "otaripper-native-build"
$OUTDIR = Join-Path $BASE_DIR "otaripper-native"

$oldProgress = $ProgressPreference
$ProgressPreference = "SilentlyContinue"

try {
    # Ensure TLS 1.2 is enabled for GitHub downloads on Windows PowerShell 5.1
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    # Preflight: Rust / Cargo
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "ERROR: Rust/Cargo not found."
        Write-Host ""

        $yn = Read-Host "Do you want to install Rust using rustup? [y/N]"
        if ($yn -match '^[Yy]') {
            Write-Host "Installing Rust (rustup)..."

            $rustupInstaller = Join-Path $BASE_DIR "rustup-init.exe"
            try {
                Invoke-WebRequest -Uri "https://win.rustup.rs" -OutFile $rustupInstaller -UseBasicParsing
                $proc = Start-Process -FilePath $rustupInstaller -ArgumentList "-y" -Wait -PassThru
                if ($proc.ExitCode -ne 0) {
                    throw "rustup-init.exe exited with code $($proc.ExitCode)."
                }
            }
            finally {
                Remove-Item -Force -ErrorAction SilentlyContinue $rustupInstaller
            }

            $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
            rustup update stable
            if ($LASTEXITCODE -ne 0) {
                throw "rustup update stable failed with exit code $LASTEXITCODE."
            }
        }
        else {
            Write-Host "ERROR: Rust not installed. Aborting."
            exit 1
        }
    }

    # Preflight: MSVC Build Tools check (when targeting MSVC)
    $rustcVv = (& rustc -vV 2>$null) -join "`n"
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to invoke rustc -vV."
    }
    $isMsvcHost = $rustcVv -match 'host:\s*\S+-pc-windows-msvc'
    if ($isMsvcHost) {
        $hasCompiler = (Get-Command cl.exe -ErrorAction SilentlyContinue) -and (Get-Command link.exe -ErrorAction SilentlyContinue)
        if (-not $hasCompiler) {
            $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
            $vsInstallPath = $null
            if (Test-Path $vswhere) {
                $vsInstallPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
            }
            if (-not $vsInstallPath) {
                Write-Host "ERROR: Visual Studio C++ Build Tools not found."
                Write-Host "Install them with:"
                Write-Host '  winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"'
                exit 1
            }
        }
    }

    # Determine whether to build from local checkout or download archive
    $useLocal = $Local.IsPresent
    $localCargo = Join-Path $BASE_DIR "Cargo.toml"
    if (-not $useLocal -and -not $PSBoundParameters.ContainsKey('Ref') -and (Test-Path $localCargo)) {
        $cargoRaw = Get-Content -Path $localCargo -Raw -ErrorAction SilentlyContinue
        if ($cargoRaw -match 'name\s*=\s*"otaripper"') {
            $ans = Read-Host "Local otaripper repository detected. Build from local checkout instead of downloading '$Ref'? [Y/n]"
            if ([string]::IsNullOrWhiteSpace($ans) -or $ans -match '^[Yy]') {
                $useLocal = $true
            }
        }
    }

    $buildDir = $null
    $createdWorkdir = $false

    Push-Location $BASE_DIR
    try {
        if ($useLocal) {
            if (-not (Test-Path $localCargo)) {
                throw "Cargo.toml not found in $BASE_DIR."
            }
            Write-Host "Using local otaripper checkout at $BASE_DIR..."
            $buildDir = $BASE_DIR
        }
        else {
            Write-Host "Downloading otaripper source ($Ref)..."

            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $WORKDIR
            New-Item -ItemType Directory -Force -Path $WORKDIR | Out-Null
            $createdWorkdir = $true
            Set-Location $WORKDIR

            Invoke-WebRequest -Uri $ZIP_URL -OutFile "otaripper.zip" -UseBasicParsing
            Write-Host "Extracting..."
            Expand-Archive -Path "otaripper.zip" -DestinationPath . -Force

            $SRC_DIR = Get-ChildItem -Directory |
                Where-Object { $_.Name -like "otaripper-*" } |
                Select-Object -First 1

            if (-not $SRC_DIR) {
                throw "Failed to locate extracted otaripper-* directory in $WORKDIR."
            }

            $buildDir = $SRC_DIR.FullName
        }

        Set-Location $buildDir

        # MSRV check (from Cargo.toml)
        $msrvLine = Get-Content "Cargo.toml" |
            Where-Object { $_ -match '^\s*rust-version\s*=' } |
            Select-Object -First 1

        if (-not $msrvLine) {
            Write-Host "WARNING: No rust-version field found in Cargo.toml."
        }
        elseif ($msrvLine -match '^\s*rust-version\s*=\s*["'']([0-9]+\.[0-9]+(?:\.[0-9]+)?)["'']') {
            $requiredRust = $Matches[1]
            $rustcVerOut = & rustc --version
            if ($LASTEXITCODE -ne 0) {
                throw "rustc --version failed with exit code $LASTEXITCODE."
            }
            $currentRust = $rustcVerOut.Split()[1]

            # Strip any pre-release suffix (e.g. -nightly, -beta.7) for [version] compatibility
            $currentRustClean = ($currentRust -split '-')[0]
            $requiredRustClean = ($requiredRust -split '-')[0]

            if ([version]$currentRustClean -lt [version]$requiredRustClean) {
                Write-Host ""
                Write-Host "ERROR: Rust version mismatch"
                Write-Host "  Installed Rust : $currentRust"
                Write-Host "  Required Rust  : $requiredRust"
                Write-Host ""
                Write-Host "Please run:"
                Write-Host "  rustup update stable"
                Write-Host ""
                exit 1
            }
        }
        else {
            Write-Host "WARNING: Could not parse rust-version from '$msrvLine'."
        }

        # Reproducible build
        Write-Host "Fetching dependencies (locked)..."
        cargo fetch --locked
        if ($LASTEXITCODE -ne 0) {
            throw "cargo fetch --locked failed with exit code $LASTEXITCODE."
        }

        $variantLabel = if ($Lite) { "Lite" } else { "Full" }
        Write-Host "Building $variantLabel version (release, CPU=native)..."

        $oldRustFlags = $env:RUSTFLAGS
        $oldEncodedRustFlags = $env:CARGO_ENCODED_RUSTFLAGS

        try {
            $sep = [char]0x1f
            if (-not [string]::IsNullOrEmpty($env:CARGO_ENCODED_RUSTFLAGS)) {
                $parts = @($env:CARGO_ENCODED_RUSTFLAGS.Split($sep))
                $parts += @("-C", "target-cpu=native")
                if ($isMsvcHost -and ($env:CARGO_ENCODED_RUSTFLAGS -notmatch 'crt-static')) {
                    $parts += @("-C", "target-feature=+crt-static")
                }
                $env:CARGO_ENCODED_RUSTFLAGS = ($parts -join $sep)
            }
            elseif (-not [string]::IsNullOrEmpty($env:RUSTFLAGS)) {
                $extra = "-C target-cpu=native"
                if ($isMsvcHost -and ($env:RUSTFLAGS -notmatch 'crt-static')) {
                    $extra += " -C target-feature=+crt-static"
                }
                $env:RUSTFLAGS = "$($env:RUSTFLAGS) $extra"
            }
            else {
                $parts = @("-C", "target-cpu=native")
                if ($isMsvcHost) {
                    $parts += @("-C", "target-feature=+crt-static")
                }
                $env:CARGO_ENCODED_RUSTFLAGS = ($parts -join $sep)
            }

            $buildArgs = @("build", "--release", "--locked")
            if ($Lite) {
                $buildArgs += "--no-default-features"
            }

            & cargo @buildArgs
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build failed with exit code $LASTEXITCODE."
            }
        }
        finally {
            $env:RUSTFLAGS = $oldRustFlags
            $env:CARGO_ENCODED_RUSTFLAGS = $oldEncodedRustFlags
        }

        $BIN = "target\release\otaripper.exe"
        if (-not (Test-Path $BIN)) {
            throw "Expected output binary not found at $BIN."
        }

        $outExeName = if ($Lite) { "otaripper-lite.exe" } else { "otaripper.exe" }
        New-Item -ItemType Directory -Force -Path $OUTDIR | Out-Null
        $outExePath = Join-Path $OUTDIR $outExeName
        Copy-Item $BIN $outExePath -Force

        Write-Host ""
        Write-Host "Build complete."
        Write-Host "Binary location:"
        Write-Host "  $outExePath"
        Write-Host ""
        Write-Host "NOTE:"
        Write-Host "This binary is optimized for THIS CPU only."
        Write-Host "Do NOT redistribute it."
    }
    finally {
        Pop-Location
        if ($createdWorkdir -and (Test-Path $WORKDIR)) {
            Write-Host "Cleaning up temporary build directory..."
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $WORKDIR
        }
    }
}
finally {
    $ProgressPreference = $oldProgress
}
