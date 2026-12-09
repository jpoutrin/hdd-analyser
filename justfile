set positional-arguments

# List available commands.
default:
    @just --list

# Build the release binary in target/release/.
build:
    cargo build --release --locked

# Run the TUI; optionally pass a folder or --disk.
run *args:
    cargo run --release --locked -- "$@"

# Check formatting, lint, and run tests.
check:
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked

# Install hdd-analyser into Cargo's local bin directory.
install:
    cargo install --locked --path .

# Remove the locally installed hdd-analyser.
uninstall:
    cargo uninstall hdd-analyser
