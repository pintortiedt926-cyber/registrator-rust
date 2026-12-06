#!/usr/bin/env python3
"""Generate a sanitized CycloneDX 1.5 JSON SBOM and optional THIRD_PARTY_LICENSES.md
from `cargo metadata --locked`.

Contains zero local filesystem paths, usernames, or hostnames.
"""

from __future__ import annotations

import argparse
from collections import Counter
import datetime as dt
import json
import subprocess
import uuid
from pathlib import Path


def render_licenses_markdown(components: list[dict], app_version: str) -> str:
    counts = Counter()
    for comp in components:
        lics = comp.get("licenses") or []
        expr = lics[0].get("expression", "UNKNOWN") if lics else "UNKNOWN"
        counts[expr] += 1

    lines = [
        f"# Third-Party Licenses (`registrator-rust` `v{app_version}`)",
        "",
        "Generated from `Cargo.lock` via `cargo metadata --format-version 1 --locked`.",
        f"Total third-party Rust crate dependencies (including dev/build dependencies resolved in lockfile): **{len(components)}**.",
        "",
        "## License Expression Summary",
        "",
        "| SPDX Expression | Crates |",
        "| :--- | ---: |",
    ]
    for expr, count in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
        lines.append(f"| `{expr}` | {count} |")

    lines.extend(
        [
            "",
            "## Full Crate Inventory",
            "",
            "| Crate | Version | License | Repository |",
            "| :--- | :--- | :--- | :--- |",
        ]
    )
    for comp in components:
        name = comp["name"]
        version = comp["version"]
        lics = comp.get("licenses") or []
        expr = lics[0].get("expression", "UNKNOWN") if lics else "UNKNOWN"
        refs = comp.get("externalReferences") or []
        repo = refs[0].get("url", "") if refs else ""
        repo_cell = f"[{repo}]({repo})" if repo.startswith(("https://", "http://")) else "—"
        lines.append(f"| `{name}` | `{version}` | `{expr}` | {repo_cell} |")

    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Generate sanitized CycloneDX 1.5 SBOM and optional third-party licenses report"
    )
    parser.add_argument("--out", required=True, help="Output CycloneDX JSON path")
    parser.add_argument(
        "--licenses-out",
        help="Optional output path for Markdown THIRD_PARTY_LICENSES.md",
    )
    args = parser.parse_args()

    raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        text=True,
    )
    meta = json.loads(raw)

    components = []
    root_comp = None
    for pkg in sorted(meta["packages"], key=lambda p: (p["name"], p["version"])):
        name = pkg["name"]
        version = pkg["version"]
        lic = pkg.get("license")
        licenses = [{"expression": lic}] if lic else []
        is_root = pkg.get("source") is None and name == "registrator-rust"
        purl = f"pkg:cargo/{name}@{version}"
        comp = {
            "type": "application" if is_root else "library",
            "bom-ref": purl,
            "name": name,
            "version": version,
            "purl": purl,
        }
        if licenses:
            comp["licenses"] = licenses
        repo = pkg.get("repository")
        if repo and repo.startswith(("https://", "http://")):
            comp["externalReferences"] = [{"type": "vcs", "url": repo}]
        if is_root:
            root_comp = comp
        else:
            components.append(comp)

    app_version = root_comp["version"] if root_comp else "7.4.0"
    sbom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{uuid.uuid4()}",
        "version": 1,
        "metadata": {
            "timestamp": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "component": root_comp
            or {
                "type": "application",
                "name": "registrator-rust",
                "version": app_version,
            },
        },
        "components": components,
    }

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(sbom, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {len(components)} library components to {out_path.name}")

    if args.licenses_out:
        lic_path = Path(args.licenses_out)
        lic_path.parent.mkdir(parents=True, exist_ok=True)
        lic_path.write_text(
            render_licenses_markdown(components, app_version),
            encoding="utf-8",
        )
        print(f"Wrote {len(components)} license entries to {lic_path.name}")


if __name__ == "__main__":
    main()
