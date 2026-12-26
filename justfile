# Print the list of available tasks
default:
    just --list

# Type check Python tooling
typecheck:
    uv run ty check

# Lint Python tooling
lint:
    uv run ruff check

# Format Python tooling
format:
    uv run ruff format

# Fix Python lint and formatting issues
fix:
    uv run ruff format
    uv run ruff check --fix

# Run Python unit tests and check the changelog
py-test:
    uv run python -m unittest discover -s oci -p 'test_*.py' -v
    uv run python -m unittest discover -s runtime -p 'test_*.py' -v
    uv run python -m unittest discover -s packaging -p 'test_*.py' -v
    uv run python packaging/release_notes.py

# Check Rust workspace formatting, lints, and tests offline
rust-check:
    cargo fmt --check
    cargo check --workspace --all-targets --offline
    cargo clippy --workspace --all-targets --offline -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --offline
    cargo test --workspace --offline

# Print the GitHub release notes that a version would get
release-notes version:
    python3 -B packaging/release_notes.py {{version}}

# Run full offline verification suite
check: typecheck lint py-test rust-check

# Run every check with bounded parallelism on a shared development host
check-shared jobs="2":
    CARGO_BUILD_JOBS={{quote(jobs)}} RUST_TEST_THREADS={{quote(jobs)}} RAYON_NUM_THREADS={{quote(jobs)}} {{quote(just_executable())}} check
