# Bundled text prices

`prices.json` is a normalized subset of [Models.dev](https://github.com/anomalyco/models.dev#api).
The original MIT notice is in `models-dev.LICENSE` and is available in the
CLI via `clausura pricing --license`. Builds and reviews use the checked-in
file and require no price lookup service.

## Updating the snapshot

Run these commands from the repository root with Python 3.9 or newer.

```sh
python3 scripts/update_pricing.py
git diff -- crates/clausura-core/data/prices.json
cargo test --workspace --locked pricing_
```

The script checks each provider file against the byte count, SHA-256 prefix
and model count from the [v2 index](https://models.dev/experimental/v2.0/index.json).
The output records the UTC retrieval date and full SHA-256 of each provider
file. To reproduce a snapshot offline, pass `--source-dir DIR --date YYYY-MM-DD`
with the matching `index.json` and `<provider>.json` files in the same directory.
Use `--output PATH` to compare a candidate with the checked-in file.

Review added or removed models, tier thresholds, cache rates and multipliers
before committing. The generator accepts text chat models with tool calling,
a supported endpoint and positive input and output prices. It skips pricing
conditions it cannot flatten and stops for unknown multipliers. Keep the
endpoint allowlist, DeepSeek peak schedule and holiday exclusions in sync
with `src/pricing.rs` and `src/types.rs`. Check the upstream license on refresh.
