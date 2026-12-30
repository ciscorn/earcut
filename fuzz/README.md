# Fuzzing

Requires nightly Rust and [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz).

Run from the repository root:

```sh
python3 fuzz/seed.py
cargo +nightly fuzz run triangulate -- -max_total_time=300 -max_len=4112 -timeout=10
```

To replay a crash:

```sh
cargo +nightly fuzz run triangulate fuzz/artifacts/triangulate/crash-...
```
