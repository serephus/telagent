# Development

```bash
cargo fmt
cargo clippy
cargo test
nix build 'path:.#default' --no-link
```

`Cargo.lock` must be tracked for a normal flake build (`nix build .#default`).
The `path:.` form is useful while the tree is dirty.
