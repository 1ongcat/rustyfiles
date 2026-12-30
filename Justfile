default:
    @just --list

check:
    cargo nextest run --manifest-path crates/rf-mac/Cargo.toml

test:
    cargo nextest run --manifest-path crates/rf-mac/Cargo.toml

build:
    bash macos/build.sh release

install: build
    mkdir -p ~/.local/libexec/handmade
    /bin/rm -rf ~/.local/libexec/handmade/rustyfiles.app
    ditto macos/build/rustyfiles.app ~/.local/libexec/handmade/rustyfiles.app
    codesign --verify --deep --strict ~/.local/libexec/handmade/rustyfiles.app
