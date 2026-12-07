# Embedding app-server on iOS

The simulator static library exports the C interface in
[the public header](../../include/codex_ios_app_server.h). On Apple Silicon
with Xcode and the workspace Rust toolchain installed, run these commands in
`codex-rs` in a disposable source checkout:

```sh
rustup target add aarch64-apple-ios-sim
cargo update --workspace
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_INCREMENTAL=false \
  cargo rustc --locked --target aarch64-apple-ios-sim \
  -p codex-app-server --lib --crate-type staticlib
```

The lockfile refresh matches the release workflow for tags that update
`workspace.package.version`. The version returned by the C interface comes
from the app-server Cargo package. Hosts can validate both the package version
and C interface revision before calling any lifecycle functions.

Create a writable application-private home containing `config.toml`, including
the intended model provider. Pass its absolute path to `codex_ios_app_server_new`.
Generate a fresh random bearer for each run and pass its SHA-256 digest to the
blocking run function from a background thread. Connect to IPv4 loopback and
complete an authenticated WebSocket `initialize` to establish readiness.

A stop request closes turn admission. In-flight turns can finish naturally or
the host can interrupt them over the existing connection. Wait for the blocking
run call to return before releasing the handle or reusing its port. On a wait
timeout, retain the handle until the run call exits.

## Run the C lifecycle test

With an Apple Silicon iOS simulator booted, run the following from `codex-rs`.
The test covers invalid inputs, stopping before startup, repeated stop, and the
single-run handle. The simulator SDK supplies the framework libraries.

```sh
scratch=$(mktemp -d "${TMPDIR:-/tmp}/codex-ios.XXXXXXXX")
mkdir -p "$scratch/home"
touch "$scratch/home/config.toml"
sdk_version=$(xcrun --sdk iphonesimulator --show-sdk-version)
archive="${CARGO_TARGET_DIR:-target}/aarch64-apple-ios-sim/debug/libcodex_app_server.a"
xcrun --sdk iphonesimulator clang -Wall -Wextra -Werror \
  -target "arm64-apple-ios${sdk_version}-simulator" \
  app-server/tests/ios/embedded_lifecycle.c "$archive" -o "$scratch/check-lifecycle" \
  -framework UIKit -framework Foundation -framework Security -framework SystemConfiguration \
  -framework Network -framework CoreFoundation -framework CoreServices \
  -lc++ -lz -lresolv -liconv -lsqlite3
codesign --force --sign - "$scratch/check-lifecycle"
xcrun simctl spawn booted "$scratch/check-lifecycle" "$scratch/home"
```
