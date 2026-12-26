$ErrorActionPreference="Continue"; $S="C:\DovetailBench\w55"; Set-Location $S; $R="$S\res"
$env:RUSTUP_HOME="C:\Rust\.rustup"; $env:CARGO_HOME="C:\Rust\.cargo"; $env:CARGO_TERM_COLOR="never"; mkdir -Force "$S\hc" | Out-Null; $env:TEMP="$S\hc"; $env:TMP="$S\hc"
$tc=Get-ChildItem C:\Rust\.rustup\toolchains -Directory | Select-Object -First 1; $env:PATH="$($tc.FullName)\bin;"+$env:PATH; $env:CARGO_TARGET_DIR="$S\tb"
cmd /c "cd new && cargo build --release -p dovetail-ffi > $R\build_ffi.txt 2>&1"; "build rc $LASTEXITCODE"; Get-Content $R\build_ffi.txt -Tail 2
Get-Item "$S\tb\release\dovetail_ffi.dll" | % { "$($_.Name) $($_.Length) $($_.LastWriteTime)" }
$env:SQLITE3_LIB="C:\Python312\DLLs\sqlite3.dll"; Start-Sleep 20
foreach($i in 1..5){ foreach($id in "core_pk_read_10k_cabi","core_pk_read_10k"){ cmd /c "tb\release\examples\bench_harness.exe --suite all --only $id --rounds 3 --md $R\c_${id}_$i.md --json $R\c_${id}_$i.json > $R\c_${id}_$i.txt 2>&1"; "$i $id rc $LASTEXITCODE"; Get-Content "$R\c_${id}_$i.txt" | ? { $_ -like '`[*' } } }
