"""Fail if the `test-hooks` feature can reach a build that takes uploads:
through the default features, through any other feature, or through the
docs.rs build. Usage: python3 check-test-hooks.py <Cargo.toml>..."""

import sys
import tomllib


def enabled_by(features, start):
    """Every feature of this package that `start` turns on, itself included."""
    seen, todo = set(), [start]
    while todo:
        name = todo.pop()
        if name in seen or name not in features:
            continue
        seen.add(name)
        todo.extend(f for f in features[name] if ":" not in f and "/" not in f)
    return seen


def problems(path):
    with open(path, "rb") as f:
        manifest = tomllib.load(f)
    features = manifest.get("features", {})
    found = []
    for name in features:
        if name != "test-hooks" and "test-hooks" in enabled_by(features, name):
            found.append(f"feature `{name}` turns on test-hooks")
    docs = manifest.get("package", {}).get("metadata", {}).get("docs", {}).get("rs", {})
    if docs.get("all-features"):
        found.append("docs.rs builds with all features, test-hooks included")
    for name in docs.get("features", []):
        if "test-hooks" in enabled_by(features, name):
            found.append(f"docs.rs feature `{name}` turns on test-hooks")
    return found


failed = False
for path in sys.argv[1:]:
    for p in problems(path):
        print(f"{path}: {p}")
        failed = True
    if not failed:
        print(f"{path}: test-hooks is off unless asked for by name")
sys.exit(1 if failed else 0)
