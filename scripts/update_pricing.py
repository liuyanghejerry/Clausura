#!/usr/bin/env python3
"""Regenerate Clausura's offline chat prices. Run manually, never at build time."""

import argparse
from datetime import date, datetime, timezone
import hashlib
import json
import math
from pathlib import Path
from urllib.request import Request, urlopen


SOURCE = "https://models.dev/experimental/v2.0/"
DEST = Path(__file__).resolve().parents[1] / "crates/clausura-core/data/prices.json"
# An upstream catalog update must never opt a new host into automatic pricing.
ENDPOINTS = {
    "anthropic": "https://api.anthropic.com/v1",
    "deepseek": "https://api.deepseek.com",
    "google": "https://generativelanguage.googleapis.com/v1beta/openai",
    "groq": "https://api.groq.com/openai/v1",
    "mistral": "https://api.mistral.ai/v1",
    "moonshotai": "https://api.moonshot.ai/v1",
    "openai": "https://api.openai.com/v1",
    "openrouter": "https://openrouter.ai/api/v1",
    "xai": "https://api.x.ai/v1",
    "zai": "https://api.z.ai/api/paas/v4",
}

# Keep this exact match in sync with deepseek_peak in pricing.rs.
DEEPSEEK_PEAK = {
    "utc_days": {"in": ["mon", "tue", "wed", "thu", "fri"]},
    "any": [
        {"all": [{"utc_hours": {"gte": start}}, {"utc_hours": {"lt": end}}]}
        for start, end in (("01:00", "04:00"), ("06:00", "10:00"))
    ],
    "not": {"holiday": {"equals": "CN"}},
}


def nonstandard(when):
    if when == {"batch": {"equals": True}} or when == {"not": {"region": {"equals": "global"}}}:
        return True
    if set(when) == {"region"}:
        return when["region"] in ({"equals": "us"}, {"equals": "eu"}, {"in": ["eu", "us"]})
    tier = when.get("service_tier", {}).get("equals")
    return tier in ("priority", "fast", "flex", "ultrafast")


def fetch(path, directory):
    if directory:
        return (directory / Path(path).name).read_bytes()
    request = Request(SOURCE + path, headers={
        "User-Agent": "Clausura-pricing-update/1.0 (+https://github.com/liuyanghejerry/Clausura)",
        "Accept": "application/json",
    })
    with urlopen(request, timeout=30) as response:
        return response.read()


def rate(provider, incoming, outgoing):
    result = {"input": incoming["price"], "output": outgoing["price"]}
    if provider == "openrouter":
        # These are routing ceilings. OpenRouter reports the final charge.
        return result
    cache = incoming.get("cache", {})
    if "read" in cache:
        result["read"] = cache["read"]
    if provider == "openai" and "write" in cache:
        result["write"] = cache["write"]["30m"]
    # Only Messages requests send explicit cache_control breakpoints.
    if provider == "anthropic" and "write" in cache:
        result["write"] = cache["write"]["5m"]
        result["write_1h"] = cache["write"]["1h"]
    return result


def card(provider, model):
    api = "messages" if provider == "anthropic" else "chat-completions"
    if model["type"] != "chat" or api not in model["api"]:
        return None
    if model["api"][api]["base_url"] != ENDPOINTS[provider]:
        raise ValueError(f"{provider}/{model['id']} changed endpoint")
    # Search-only products and models without tools are outside the review API.
    if not model.get("capabilities", {}).get("tools", {}).get("supported"):
        return None
    cost = model.get("cost", {})
    text = cost.get("text", {})
    if not all(text.get(side, {}).get("price", 0) > 0 for side in ("input", "output")):
        return None
    if any("unit" in part for part in text.values()):
        return None
    incoming, outgoing = text["input"], text["output"]
    tiers = [rate(provider, incoming, outgoing)]
    changes = {}
    for side, part in enumerate((incoming, outgoing)):
        for override in part.get("overrides", []):
            when = override["when"]
            if when == {"batch": {"equals": True}}:
                continue
            if set(when) != {"context"}:
                # Do not silently flatten dates, schedules or unrecognized conditions.
                return None
            (op, threshold), = when["context"].items()
            if op not in ("gt", "gte"):
                raise ValueError(f"Unknown context condition {when}")
            start = threshold + int(op == "gt")
            changes.setdefault(start, [{}, {}])[side] = override
    for start, (in_delta, out_delta) in sorted(changes.items()):
        incoming, outgoing = incoming | in_delta, outgoing | out_delta
        tiers.append({"min_input": start, **rate(provider, incoming, outgoing)})
    for tier in tiers:
        if (min(tier["input"], tier["output"]) <= 0
                or not all(math.isfinite(v) and v >= 0 for v in tier.values())):
            raise ValueError(f"Invalid rates for {model['id']}")
    # Budget reservations use the price at the estimated upper input bound.
    for lower, upper in zip(tiers, tiers[1:]):
        if any(lower.get(k, 0) > upper.get(k, 0) for k in ("input", "output", "read", "write")):
            raise ValueError(f"Review decreasing context tiers for {model['id']}")
    result = {"rates": tiers}
    if model.get("status") == "deprecated":
        result["deprecated"] = True
    # The request builder uses standard global service, no batch or priority.
    for rule in cost.get("multipliers", []):
        when = rule["when"]
        if nonstandard(when):
            continue
        if set(when) == {"date"} and set(when["date"]) == {"gte"} and "change" not in result:
            factor = rule["factor"]["text"]
            if not math.isfinite(factor) or factor <= 0:
                raise ValueError(f"Invalid multiplier for {model['id']}")
            result["change"] = [date.fromisoformat(when["date"]["gte"]).isoformat(), factor]
        elif provider == "deepseek" and when == DEEPSEEK_PEAK and rule["factor"] == 2:
            result["peak"] = True
        else:
            raise ValueError(f"Review multiplier for {model['id']}: {rule}")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-dir", type=Path, help="Local index.json and <provider>.json files")
    parser.add_argument("--date", type=date.fromisoformat, default=datetime.now(timezone.utc).date())
    parser.add_argument("--output", type=Path, default=DEST)
    args = parser.parse_args()
    index = json.loads(fetch("index.json", args.source_dir))
    if index["version"] != 1:
        raise ValueError("Check Models.dev index format")
    data = {}
    for name in sorted(ENDPOINTS):
        raw = fetch(f"providers/{name}.json", args.source_dir)
        meta = index["providers"][name]
        sha = hashlib.sha256(raw).hexdigest()
        source = json.loads(raw)
        if (len(raw), sha[:16], source["id"], len(source["models"])) != (
            meta["bytes"], meta["hash"], name, meta["model_count"]
        ):
            raise ValueError(f"Invalid or changed {name} shard, rerun with a consistent index")
        models = {}
        for key, model in sorted(source["models"].items()):
            if key != model["id"]:
                raise ValueError(f"Unexpected model key {key}")
            price = card(name, model)
            if price:
                models[key] = price
        if not models:
            raise ValueError(f"No usable prices for {name}")
        print(f"{name}  {len(models)}")
        data[name] = {"sha256": sha, "models": models}
    # One model per line keeps price changes reviewable.
    blocks = []
    for name, provider in data.items():
        rows = ",\n".join(f"      {json.dumps(k)}: {json.dumps(v)}"
                          for k, v in provider["models"].items())
        blocks.append(f'  "{name}": {{"sha256": "{provider["sha256"]}", "models": {{\n{rows}\n  }}}}')
    output = '{"date": ' + json.dumps(args.date.isoformat()) + ', "providers": {\n' + ",\n".join(blocks) + "\n}}\n"
    json.loads(output)
    args.output.write_text(output, encoding="utf-8")


if __name__ == "__main__":
    main()
