# 배포용 빌드: exe에 이 PC의 사용자 폴더 경로가 남지 않게 한다.
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
$prefix = $env:USERPROFILE

# 환경 변수로 준 옵션은 .cargo/config.toml의 rustflags를 대신하므로 정적 링크 옵션도 함께 지정
$flags = @('-Ctarget-feature=+crt-static', "--remap-path-prefix=$prefix=~", "--remap-path-prefix=$PSScriptRoot=.") # 뒤에 쓴 규칙이 우선
# OneDrive는 폴더에 읽기 전용 속성을 붙여 일부 크레이트의 빌드가 실패하므로, 중간 파일은 임시 폴더에 만든다
$build = Join-Path $env:TEMP 'nasconnect-build'
$old = $env:CARGO_ENCODED_RUSTFLAGS, $env:CFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
    # C 라이브러리(aws-lc)의 __FILE__ 경로 앞부분 제거
    $env:CFLAGS = "/d1trimfile:$prefix\"
    cargo build --release --locked --target-dir $build
    if ($LASTEXITCODE -ne 0) { throw '빌드 실패' }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS, $env:CFLAGS = $old
}

$exe = Join-Path $PSScriptRoot 'target\release\nasconnect.exe'
New-Item -ItemType Directory -Force (Split-Path $exe) | Out-Null
Copy-Item -LiteralPath (Join-Path $build 'release\nasconnect.exe') -Destination $exe -Force
$bytes = [IO.File]::ReadAllBytes($exe)
$name = Split-Path $prefix -Leaf
foreach ($enc in [Text.Encoding]::GetEncoding(28591), [Text.Encoding]::Unicode) {
    if ($enc.GetString($bytes).IndexOf("\Users\$name", [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "exe에 사용자 폴더 경로가 남아 있습니다: $exe"
    }
}
# 프로젝트 폴더 경로(드라이브 문자 제외, UTF-8)도 남지 않아야 함
$latin = [Text.Encoding]::GetEncoding(28591)
$folder = $PSScriptRoot
if ($folder.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { $folder = $folder.Substring($prefix.Length) }
$folder = $latin.GetString([Text.Encoding]::UTF8.GetBytes($folder.TrimStart('\')))
if ($latin.GetString($bytes).IndexOf($folder, [StringComparison]::Ordinal) -ge 0) {
    throw "exe에 프로젝트 폴더 경로가 남아 있습니다: $exe"
}
Write-Host "완료: $exe"
Write-Host "SHA256: $((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLower())"
