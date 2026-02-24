# fritz

`fritz` is a Rust CLI that orchestrates Juliet runs from JulietScript specs.

It provides commands to:
- Generate and lint a JulietScript spec from source files.
- Run a background heartbeat loop for a Juliet role.
- List active background runs.
- Stop a specific run by id.

## Requirements

- Rust (edition 2024 compatible toolchain)
- `codex` CLI on `PATH`
- `juliet` CLI on `PATH`, or a sibling checkout at `../juliet`
- `julietscript-lint` on `PATH`, or a sibling checkout at `../julietscript`

## Build

```bash
cargo build
```

## Usage

Show top-level help:

```bash
cargo run -- --help
```

Generate and lint a JulietScript spec:

```bash
cargo run -- init \
  --file path/to/source1.md \
  --file path/to/source2.md \
  --prompt "operator intent" \
  --operator-email "operator@example.com"
```

Start a background run:

```bash
cargo run -- run <juliet_role> with <julietscript_file> --heartbeat-minutes 5
```

List running Fritz processes:

```bash
cargo run -- list
```

Stop a run:

```bash
cargo run -- kill <fritz_id>
```

## Runtime Files

`fritz` stores runtime artifacts under `.fritz/`:
- `specs/` generated JulietScript files
- `runs/` run metadata JSON files
- `logs/` orchestration logs
- `tmp/` temporary files

## License

MIT. See [LICENSE](LICENSE).
