$ErrorActionPreference="Continue"; $S="C:\DovetailBench\val_f245187"; $R="$S\res"; Set-Location $S
function Say($m){ "$(Get-Date -Format HH:mm:ss) $m" | Out-File -Append -Encoding ascii "$R\progress.txt" }
$env:RUSTUP_HOME="C:\Rust\.rustup"; $env:CARGO_HOME="C:\Rust\.cargo"; $env:CARGO_TERM_COLOR="never"; $env:TEMP="$S\tmp"; $env:TMP="$S\tmp"; mkdir -Force "$S\tmp" | Out-Null
$env:PATH="C:\Python312\DLLs;C:\Rust\.cargo\bin;C:\Program Files\PostgreSQL\18\bin;"+$env:PATH
$tc=Get-ChildItem C:\Rust\.rustup\toolchains -Directory | Select-Object -First 1; $env:PATH="$($tc.FullName)\bin;"+$env:PATH; Remove-Item -Force "$R\*"
$sq="$(Get-Command sqlite3.dll -EA 0 | % Source)"; Say "start $(rustc --version) sqlite $sq"
Copy-Item hardening_suite.rs new\crates\dovetail-pgwire\examples\
foreach($v in "new","old"){ Copy-Item C:\DovetailBench\cross_platform\pg18_and_scaling_bench.rs "$v\crates\dovetail-pgwire\examples\"
  cmd /c "cd $v && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire --example pg18_and_scaling_bench > $R\build_$v.txt 2>&1 && cargo build --release -p dovetail-db --example bench_harness >> $R\build_$v.txt 2>&1"; $b=$LASTEXITCODE; Say "build $v rc $b"; if($b){ Say "STOPPED"; exit 1 } }
function Pg($v,$i){ cmd /c "$v\target\release\examples\pg18_and_scaling_bench.exe --mode pg18-4v --server-bin $S\$v\target\release\dovetail-pgwire.exe --pg-addr 127.0.0.1:15432 --pg-user postgres --pg-pass dt_secret --pg-db dovetail --out-json $R\pg_${v}_$i.json > $R\pg_${v}_$i.txt 2>&1"; Say "pg $v round $i rc $LASTEXITCODE" }
foreach($i in 1,2,3){ if($i%2){ Pg new $i; Pg old $i } else { Pg old $i; Pg new $i } }
foreach($v in "new","old"){ cmd /c "$v\target\release\examples\bench_harness.exe --suite all --rounds 3 --md $R\sqlite_$v.md --json $R\sqlite_$v.json > $R\sqlite_$v.txt 2>&1"; Say "sqlite $v rc $LASTEXITCODE" }
Say "COMPARED"
cmd /c "cd new && cargo test --release --workspace --no-fail-fast > $R\workspace.txt 2>&1"; Say "workspace rc $LASTEXITCODE"
cmd /c "cd new && cargo build --release -p dovetail-pgwire --example hardening_suite > $R\build_suite.txt 2>&1 && set CARGO_TARGET_DIR=$S\tfp&& cargo build --release -p dovetail-pgwire --example hardening_suite --features dovetail-db/failpoints >> $R\build_suite.txt 2>&1"; Say "suite build rc $LASTEXITCODE"
mkdir -Force r1,r2 | Out-Null; $H="$S\new\target\release\examples\hardening_suite.exe"
cmd /c "cd r1 && $H --mode durability --out-json $R\durability.json > $R\durability.txt 2>&1"; Say "durability rc $LASTEXITCODE"
cmd /c "cd r2 && $H --mode crash --failpoint-bin $S\tfp\release\examples\hardening_suite.exe --out-json $R\crash.json > $R\crash.txt 2>&1"; Say "crash rc $LASTEXITCODE"
$A=(Get-ChildItem new\target\release\deps\alter_table-*.exe | Sort-Object LastWriteTime | Select-Object -Last 1).FullName; $env:ALTER_SEEDS="20000..22000"
cmd /c "$A random > $R\alter_seeds.txt 2>&1"; Say "alter 2000 seeds rc $LASTEXITCODE"
Compress-Archive -Force "$R\*" "$S\res.zip"
$tok=(Invoke-RestMethod -Headers @{Metadata="true"} "http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource=https://storage.azure.com/").access_token
Invoke-WebRequest -UseBasicParsing -Method Put -InFile "$S\res.zip" -Uri "https://stdovetailbench4656.blob.core.windows.net/benchmarks/results/val_f245187/windows_res.zip" -Headers @{Authorization="Bearer $tok";"x-ms-version"="2020-10-02";"x-ms-blob-type"="BlockBlob"} | Out-Null
Say "DONE"
