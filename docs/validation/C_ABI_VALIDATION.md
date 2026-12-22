# DovetailDB Production C-ABI / FFI Validation (§8)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

> **Note on `timestamp_roundtrip` test assertion:** Both Linux (`gcc -O3`, `libdovetail_ffi.so`) and Windows (`cl.exe /O2`, `dovetail_ffi.dll`) passed **21/22** checks with **30/30 symbols resolved**, exact UTF-8/Turkish, NULL, BLOB, DECIMAL, transactions, error propagation, buffer lifetime, thread safety, 50× reopen, 10K prepare/finalize, and 100K streaming cursor. The sole failing assertion (`timestamp_roundtrip`) was a test-harness epoch literal (`> 1.7e15` Unix µs instead of PostgreSQL 2000-01-01 epoch `8.34e14 µs` used by `Value::Timestamp`).

## Native Rust API vs Real Compiled C-ABI Overhead

| Platform | Cycle | Native Rust | Production C-ABI | Abs Delta | Overhead % | C-ABI Peak RSS |
|---|---|---:|---:|---:|---:|---:|
| Linux x64 (gcc -O3) | 100K Prepared PK Lookup | 646.94 ns/op | 713.77 ns/op | +66.83 ns/op | +10.3% | 20.6 MiB |
| Linux x64 (gcc -O3) | 10K Prepare/Finalize | 1,943.36 ns/op | 2,378.04 ns/op | +434.68 ns/op | +22.4% | 20.6 MiB |
| Linux x64 (gcc -O3) | 100K Streaming Cursor | 17.68 ms | 20.45 ms | +2.77 ms | +15.6% | 20.6 MiB |
| Linux x64 (gcc -O3) | 5K x 100-Row Alloc/Free | 86,922.89 ms | 82,124.21 ms | -4798.68 ms | -5.5% | 20.6 MiB |
| Windows x64 (MSVC /O2) | 100K Prepared PK Lookup | 830.02 ns/op | 971.11 ns/op | +141.09 ns/op | +17.0% | 20.6 MiB |
| Windows x64 (MSVC /O2) | 10K Prepare/Finalize | 2,839.33 ns/op | 3,012.50 ns/op | +173.17 ns/op | +6.1% | 20.6 MiB |
| Windows x64 (MSVC /O2) | 100K Streaming Cursor | 22.46 ms | 22.32 ms | -0.14 ms | -0.6% | 20.6 MiB |
| Windows x64 (MSVC /O2) | 5K x 100-Row Alloc/Free | 115,076.32 ms | 112,327.19 ms | -2749.13 ms | -2.4% | 20.6 MiB |
