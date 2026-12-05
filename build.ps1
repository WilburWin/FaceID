$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$dist = Join-Path $root 'dist'
$cache = Join-Path $root 'target\faceid-assets'
$out = Join-Path $cache 'app'
New-Item -ItemType Directory -Path $dist, $out, $cache -Force | Out-Null

function Fetch($Url, $Path, $Sha256) {
    if (-not (Test-Path -LiteralPath $Path) -or
        (Get-FileHash -LiteralPath $Path).Hash -ne $Sha256) {
        & curl.exe --fail --silent --show-error --location --retry 2 --output $Path $Url
        if ($LASTEXITCODE -ne 0) { throw "Download failed for $Url" }
    }
    if ((Get-FileHash -LiteralPath $Path).Hash -ne $Sha256) { throw "Unexpected SHA-256 for $Path" }
}

$zoo = 'https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models'
$yuNetUrl = "$zoo/face_detection_yunet/face_detection_yunet_2023mar.onnx"
$sFaceUrl = "$zoo/face_recognition_sface/face_recognition_sface_2021dec_int8.onnx"
Fetch $yuNetUrl (Join-Path $out 'yunet.onnx') '8F2383E4DD3CFBB4553EA8718107FC0423210DC964F9F4280604804ED2552FA4'
Fetch $sFaceUrl (Join-Path $out 'sface.onnx') '2B0E941E6F16CC048C20AEE0C8E31F569118F65D702914540F7BFDC14048D78A'

$runtime = Join-Path $cache 'onnxruntime.1.22.0.zip'
$runtimeUrl = 'https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.22.0/microsoft.ml.onnxruntime.1.22.0.nupkg'
Fetch $runtimeUrl $runtime 'D571E63A2329BAACB713F441E65AD75284DE354DB6E1AC435FE4BEBBB417986A'
$runtimeDir = Join-Path $cache 'onnxruntime'
Expand-Archive -LiteralPath $runtime -DestinationPath $runtimeDir -Force
Copy-Item -LiteralPath (Join-Path $runtimeDir 'runtimes\win-x64\native\onnxruntime.dll') -Destination $out
Copy-Item -LiteralPath (Join-Path $runtimeDir 'runtimes\win-x64\native\onnxruntime_providers_shared.dll') -Destination $out

$licenses = Join-Path $out 'licenses'
New-Item -ItemType Directory -Path $licenses -Force | Out-Null
Copy-Item -LiteralPath (Join-Path $runtimeDir 'LICENSE') -Destination (Join-Path $licenses 'onnxruntime.txt')
Copy-Item -LiteralPath (Join-Path $runtimeDir 'ThirdPartyNotices.txt') -Destination $licenses
$raw = 'https://raw.githubusercontent.com/opencv/opencv_zoo/main/models'
foreach ($model in @('face_detection_yunet', 'face_recognition_sface')) {
    $licensePath = Join-Path $licenses "$model.txt"
    if (-not (Test-Path -LiteralPath $licensePath)) {
        Invoke-WebRequest -UseBasicParsing "$raw/$model/LICENSE" -OutFile $licensePath
    }
}

Push-Location -LiteralPath $root
try {
    cargo build --locked --release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed.' }
} finally {
    Pop-Location
}

$release = Join-Path $root 'target\x86_64-pc-windows-msvc\release'
Copy-Item -LiteralPath (Join-Path $release 'faceid.exe'), (Join-Path $release 'faceid_provider.dll') -Destination $out

$wixZip = Join-Path $cache 'wix.zip'
Fetch 'https://api.nuget.org/v3-flatcontainer/wix/3.14.1/wix.3.14.1.nupkg' $wixZip '15D50463C73DCE31FBEA5440AC33AF47E92D54D4188166D207E9E39577B8FE0F'
$wix = Join-Path $cache 'wix'
$tools = Join-Path $wix 'tools'
if (-not (Test-Path -LiteralPath (Join-Path $tools 'candle.exe'))) {
    Expand-Archive -LiteralPath $wixZip -DestinationPath $wix -Force
}
$object = Join-Path $cache 'FaceID.wixobj'
$setup = Join-Path $dist 'FaceID-Setup-0.4.0-x64.msi'
& (Join-Path $tools 'candle.exe') -nologo -arch x64 "-dApp=$out" "-dSource=$root" -out $object (Join-Path $root 'installer\FaceID.wxs')
if ($LASTEXITCODE -ne 0) { throw 'Installer compilation failed.' }
& (Join-Path $tools 'light.exe') -nologo -ext WixUIExtension -cultures:zh-cn -out $setup $object
if ($LASTEXITCODE -ne 0) { throw 'Installer packaging failed.' }
Write-Host "Installer: $setup"
