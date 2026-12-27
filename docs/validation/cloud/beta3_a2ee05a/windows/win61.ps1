$ErrorActionPreference="Continue"; $S="C:\DovetailBench\w61"; $N="$S\new"; $R="$S\res"; Set-Location $S
function Say($m){ "$(Get-Date -Format HH:mm:ss) $m" | Out-File -Append -Encoding ascii "$R\progress.txt" }
$env:RUSTUP_HOME="C:\Rust\.rustup"; $env:CARGO_HOME="C:\Rust\.cargo"; $env:CARGO_TERM_COLOR="never"; mkdir -Force "$S\tmp",$N | Out-Null; $env:TEMP="$S\tmp"; $env:TMP="$S\tmp"
$tc=Get-ChildItem C:\Rust\.rustup\toolchains -Directory | Select-Object -First 1; $env:PATH="$($tc.FullName)\bin;"+$env:PATH
Say "start"; tar -xzf src.tgz -C new; Get-ChildItem new\crates -Recurse -Filter *.rs | % { $_.LastWriteTime=Get-Date }
$env:CARGO_PROFILE_RELEASE_LTO="off"; $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS="16"; $env:CARGO_TARGET_DIR="C:\DovetailBench\w43\tq"
cmd /c "cd new && cargo test --release --workspace --no-fail-fast > $R\workspace.txt 2>&1"; Say "workspace rc $LASTEXITCODE"
$env:CARGO_TARGET_DIR="C:\DovetailBench\w43\tfp"; cmd /c "cd new && cargo test --release -p dovetail-db -p dovetail-storage -p dovetail-wal --features dovetail-db/failpoints --no-fail-fast > $R\failpoint_tests.txt 2>&1"; Say "failpoint tests rc $LASTEXITCODE"
Remove-Item env:CARGO_PROFILE_RELEASE_LTO,env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS; $env:CARGO_TARGET_DIR="$S\tb"
cmd /c "cd new && cargo build --release -p dovetail-db --example compare_sqlite --example tmp_pause --example bench_harness -p dovetail-pgwire --bin dovetail-pgwire --example pgwire_bench > $R\build.txt 2>&1"; Say "build rc $LASTEXITCODE"
cmd /c "cd new && cargo build --release -p dovetail-ffi >> $R\build.txt 2>&1"; Say "ffi rc $LASTEXITCODE"; $env:DOVETAIL_FFI_LIB="$S\tb\release\dovetail_ffi.dll"
if(-not $env:SQLITE3_LIB){ $d=Get-ChildItem C:\Python*,"C:\Program Files\Python*",C:\DovetailBench,C:\sqlite* -Recurse -Filter sqlite3.dll -EA 0 | Select-Object -First 1; if($d){ $env:SQLITE3_LIB=$d.FullName } }; Say "sqlite $env:SQLITE3_LIB"
foreach($i in 1,2,3){ mkdir -Force "$S\cmp$i" | Out-Null; cmd /c "tb\release\examples\compare_sqlite.exe $S\cmp$i 1000000 > $R\sqlite$i.txt 2>&1"; Say "compare rc $LASTEXITCODE" }
mkdir -Force "$S\hn" | Out-Null; $env:TEMP="$S\hn"; $env:TMP="$S\hn"; cmd /c "tb\release\examples\bench_harness.exe --suite all --rounds 3 --md $R\harness.md --json $R\harness.json > $R\harness.txt 2>&1"; Say "harness rc $LASTEXITCODE"; $env:TEMP="$S\tmp"; $env:TMP="$S\tmp"
foreach($i in 1,2){ foreach($w in 1,8){ $d="$S\pause${i}_$w"; mkdir -Force $d | Out-Null; $o=& "$S\tb\release\examples\tmp_pause.exe" "$d\t.dtdb" 60 $w 2>&1; "$o" | Out-File -Append -Encoding ascii "$R\pause.txt"; Say "pause $w rc $LASTEXITCODE" } }
mkdir -Force "$S\reh" | Out-Null; cmd /c "cd reh && ..\tb\release\examples\pgwire_bench.exe --profile soak --scenario 60 --soak-secs 600 --server-bin $S\tb\release\dovetail-pgwire.exe --telemetry-dir $R\tel --out-json $R\reh.json --out-md $R\reh.md > $R\reh.txt 2>&1"; Say "rehearsal rc $LASTEXITCODE"
$env:PGCLIENTENCODING="UTF8"; $env:PGPASSWORD="PASSWORD"; $env:PATH="C:\Program Files\PostgreSQL\18\bin;"+$env:PATH
@'
CREATE TABLE cu(id bigint PRIMARY KEY, name text, city text);
CREATE TABLE o(id bigint PRIMARY KEY, cu bigint, amount bigint, note text);
CREATE TABLE li(id bigint PRIMARY KEY, o bigint, qty bigint, price double precision, tag text);
CREATE TABLE w(id bigint PRIMARY KEY, v bigint, t text);
INSERT INTO cu SELECT g, 'cust' || g, 'city' || g % 50 FROM generate_series(1, 10000) g;
INSERT INTO o SELECT g, g % 10000 + 1, g * 7 % 1000, 'note ' || g FROM generate_series(1, 100000) g;
INSERT INTO li SELECT g, g % 100000 + 1, g % 17, (g % 1000) * 0.5, 'tag' || g % 100 FROM generate_series(1, 1000000) g;
INSERT INTO w SELECT g, 0, 'some text ' || g FROM generate_series(1, 100000) g;
CREATE INDEX o_cu ON o(cu);
'@ | Set-Content -Encoding ascii load.sql
$heavy=[ordered]@{
 count_sum="SELECT count(*), sum(qty) FROM li"; filter="SELECT count(*) FROM li WHERE qty = 3 AND price > 100"
 group="SELECT tag, count(*), sum(qty) FROM li GROUP BY tag ORDER BY tag"; group_many="SELECT count(*) FROM (SELECT o, sum(qty) FROM li GROUP BY o) s"
 topk="SELECT id, price FROM li ORDER BY price DESC, id LIMIT 10"; order_pk_limit="SELECT id, tag FROM li ORDER BY id LIMIT 10"; order_pk_desc="SELECT id, tag FROM li ORDER BY id DESC LIMIT 10"
 join2="SELECT count(*), sum(li.qty) FROM li JOIN o ON li.o = o.id WHERE o.amount < 100"
 join3="SELECT cu.city, sum(li.qty) FROM li JOIN o ON li.o = o.id JOIN cu ON o.cu = cu.id GROUP BY cu.city ORDER BY cu.city"
 distinct="SELECT count(DISTINCT o) FROM li"; window="SELECT max(r) FROM (SELECT row_number() OVER (PARTITION BY cu ORDER BY amount, id) r FROM o) s"
 like="SELECT count(*) FROM li WHERE tag LIKE '%g7%'"; exists="SELECT count(*) FROM cu WHERE EXISTS (SELECT 1 FROM o WHERE o.cu = cu.id AND o.amount > 990)"
 read_all="SELECT id, qty, tag FROM li WHERE id <= 200000 ORDER BY id" }
foreach($k in $heavy.Keys){ "\timing on`n$($heavy[$k]);" | Set-Content -Encoding ascii "h_$k.sql" }
"SELECT 1;" | Set-Content -Encoding ascii one.pgb
"\set k random(1, 100000)`nSELECT id, cu, amount, note FROM o WHERE id = :k;" | Set-Content -Encoding ascii pk.pgb
"\set k random(1, 99000)`nSELECT id, amount FROM o WHERE id BETWEEN :k AND :k + 100 ORDER BY id;" | Set-Content -Encoding ascii range.pgb
"\set k random(1, 100000)`nUPDATE w SET v = v + 1 WHERE id = :k;" | Set-Content -Encoding ascii upd.pgb
"\set k random(1, 100000)`nBEGIN;`nSELECT v FROM w WHERE id = :k;`nUPDATE w SET v = v + 1 WHERE id = :k;`nCOMMIT;" | Set-Content -Encoding ascii tx.pgb
# Every 2 s: private memory of all processes of the server, and once what they share
@'
param($S)
while(-not (Test-Path "$S\stop.txt")){ $l=(Get-Content "$S\label.txt" -EA 0); if($l){ $name=if($l -like "pg*"){"postgres%"}else{"dovetail-pgwire%"}
 $p=Get-CimInstance -Query "SELECT WorkingSet,WorkingSetPrivate FROM Win32_PerfFormattedData_PerfProc_Process WHERE Name LIKE '$name'" -EA 0
 if($p){ $own=($p | Measure-Object WorkingSetPrivate -Sum).Sum; $common=($p | % { $_.WorkingSet-$_.WorkingSetPrivate } | Measure-Object -Maximum).Maximum
  "$l $([int](($own+$common)/1MB)) $(@($p).Count)" | Out-File -Append -Encoding ascii "$S\res\ram.txt" } }; Start-Sleep 2 }
'@ | Set-Content -Encoding ascii ram.ps1
$sampler=Start-Process -PassThru -WindowStyle Hidden powershell.exe -ArgumentList "-NoProfile","-ExecutionPolicy","Bypass","-File","$S\ram.ps1","$S"
function Q($port,$db,$q){ psql -X -h 127.0.0.1 -p $port -U postgres -d $db -Atc $q 2>&1 | % { "$_" } }
function Out($m){ $m | Out-File -Append -Encoding ascii "$R\wire.txt" }
$md=[Security.Cryptography.MD5]::Create()
function Bench($v,$port,$db,$scripts){ foreach($q in $scripts){ foreach($c in 1,32){ $j=[Math]::Min($c,4)
 $o=pgbench -n -h 127.0.0.1 -p $port -U postgres -T 5 -M prepared -c $c -j $j -f "$S\$q.pgb" $db 2>&1 | % { "$_" }
 foreach($l in $o){ if($l -match '^tps = ([\d.]+)'){ Out "$v ${q}_c$c $($matches[1])" } elseif($l -match 'error|failed' -and $l -notmatch 'failed transactions: 0'){ Out "# $v ${q}_c$c $l" } } } } }
function Work($v,$port,$db){
 "$v" | Set-Content "$S\label.txt"; $w=[Diagnostics.Stopwatch]::StartNew(); cmd /c "psql -X -q -v ON_ERROR_STOP=1 -h 127.0.0.1 -p $port -U postgres -d $db -f load.sql > NUL 2> $R\load_$v.err"; Out "$v load $($w.ElapsedMilliseconds) rc $LASTEXITCODE"
 Q $port $db "ANALYZE" | Out-Null
 foreach($k in $heavy.Keys){ $t=@(); foreach($n in 1..5){ cmd /c "psql -X -q -At -h 127.0.0.1 -p $port -U postgres -d $db -f h_$k.sql > out.txt 2> err.txt"
   $l=[IO.File]::ReadAllLines("$S\out.txt"); $t+=[double](($l | ? { $_ -like 'Time: *' }) -replace '^Time: ([\d.]+).*','$1'); if((Get-Item err.txt).Length){ Out "# $v $k $(Get-Content err.txt -TotalCount 1)" } }
  $rows=($l | ? { $_ -notlike 'Time: *' }) -join "`n"; $h=[BitConverter]::ToString($md.ComputeHash([Text.Encoding]::UTF8.GetBytes($rows))).Replace("-","").Substring(0,8)
  Out "$v $k $(($t | Sort-Object)[2]) $h" }
 Bench $v $port $db @("one","pk","range","upd","tx"); Out "$v sum_w $(Q $port $db 'SELECT count(*), sum(v) > 0 FROM w')" }
function SetSync($m){ if($m){ Q 15432 postgres "ALTER SYSTEM SET wal_sync_method = '$m'" | Out-Null } else { Q 15432 postgres "ALTER SYSTEM RESET wal_sync_method" | Out-Null }; Q 15432 postgres "SELECT pg_reload_conf()" | Out-Null; Start-Sleep 2; Out "# sync $(Q 15432 postgres 'SHOW wal_sync_method')" }
function Dovetail($i){ Stop-Service postgresql-x64-18 -EA 0; $d="$S\srv$i"; mkdir -Force $d | Out-Null
 $pr=Start-Process -PassThru -WindowStyle Hidden "$S\tb\release\dovetail-pgwire.exe" -ArgumentList "$d\x.dtdb","--port","15999" -RedirectStandardError "$R\srv_$i.err" -RedirectStandardOutput "$R\srv_$i.out"; Start-Sleep 2
 Work "dt" 15999 "postgres"; Q 15999 postgres "CHECKPOINT" | Out-Null
 Out "dt disk $([math]::Round((Get-Item $d\x.dtdb).Length/1MB,1)) log $([math]::Round((Get-Item $d\x.dtdb.dtwal).Length/1MB,1)) peak $([int]((Get-Process -Id $pr.Id).PeakWorkingSet64/1MB))"; Set-Content "$S\label.txt" ""; Stop-Process -Id $pr.Id -Force; $pr.WaitForExit() }
function Postgres($i){ Start-Service postgresql-x64-18; Start-Sleep 5; SetSync "fdatasync"; Q 15432 postgres "CREATE DATABASE cmp61_$i" | Out-Null; $db="cmp61_$i"
 if($i -eq 1){ & { Q 15432 postgres "SELECT version()"; Q 15432 postgres "SELECT name || '=' || setting || coalesce(unit,'') FROM pg_settings WHERE name IN ('shared_buffers','shared_memory_size','work_mem','max_parallel_workers_per_gather','jit','max_wal_size','synchronous_commit')" } | Out-File -Encoding ascii "$R\pg_settings.txt" }
 Work "pg" 15432 $db; Q 15432 $db "CHECKPOINT" | Out-Null
 Out "pg disk $(Q 15432 $db "SELECT round(sum(pg_total_relation_size(oid))/1048576.0, 1) FROM pg_class WHERE relname IN ('cu','o','li','w')") log $(Q 15432 $db 'SELECT round(sum(size)/1048576.0, 1) FROM pg_ls_waldir()')"
 SetSync $null; Bench "pgdefault" 15432 $db @("upd","tx"); Set-Content "$S\label.txt" ""; Q 15432 postgres "DROP DATABASE $db" | Out-Null }
foreach($i in 1,2,3){ Out "# round $i"; if($i -eq 2){ Postgres $i; Dovetail $i } else { Dovetail $i; Postgres $i }; Say "round $i" }
Set-Content "$S\stop.txt" "x"; Start-Service postgresql-x64-18
Say "DONE"; Compress-Archive -Force "$R\*" "$S\res61.zip"
Invoke-WebRequest -UseBasicParsing -Method Put -InFile "$S\res61.zip" -Uri ((Get-Content "$S\put.url" -Raw).Trim()) -Headers @{"x-ms-blob-type"="BlockBlob"} | Out-Null
