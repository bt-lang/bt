"""Run the selected BT binary against the reviewed CLI output, without updating it."""

import argparse
import re
import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
TEST = ROOT / "tests" / "test.bt"
EXPECTED = TEST.with_name("test.expected.txt")


def check_methods():
    """Require a named, executable case for every method in the VM's core lists."""
    source = TEST.read_text(encoding="utf-8")
    vm = (ROOT / "src/vm.rs").read_text(encoding="utf-8")
    binary = (ROOT / "src/libs/bytes.rs").read_text(encoding="utf-8")
    labels = set()
    for kind in ("array", "object", "number", "string", "bytes", "regex", "math"):
        code = binary if kind == "bytes" else vm
        function = {"bytes": "is_method", "regex": "call_regex_method"}.get(
            kind, f"is_{kind}_method"
        )
        body = re.search(rf"fn {function}\(.*?\n    \}}", code, re.S)
        if not body:
            raise SystemExit(f"Cannot locate the {kind} method list in {function}")
        methods = set(re.findall(r'"([a-z][a-z_0-9]*)"', body.group()))
        if not methods:
            raise SystemExit(f"Empty {kind} method list in {function}")
        for name in sorted(methods):
            label = f"{kind}.{name}"
            if source.count(f"show('{label}',") != 1 or f".{name}(" not in source:
                raise SystemExit(f"Missing or duplicate test.bt case for {label}")
            labels.add(label.encode("ascii"))
    return labels


def main():
    """Fail on hangs, nonzero exit, diagnostics, or even a single changed byte."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bt", required=True, type=Path, help="BT executable to verify")
    args = parser.parse_args()
    methods = check_methods()
    expected = EXPECTED.read_bytes()
    try:
        proc = subprocess.run(
            [args.bt.resolve(strict=True), TEST],
            cwd=ROOT,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=30,
        )
    except subprocess.TimeoutExpired:
        raise SystemExit("test.bt did not finish in 30 seconds") from None
    if proc.returncode or proc.stderr:
        detail = (proc.stderr or proc.stdout)[-2000:].decode("utf-8", "replace")
        raise SystemExit(f"test.bt failed with exit code {proc.returncode}\n{detail}")
    if proc.stdout != expected:
        actual = proc.stdout.splitlines(keepends=True)
        golden = expected.splitlines(keepends=True)
        for i in range(max(len(actual), len(golden))):
            want = golden[i] if i < len(golden) else None
            got = actual[i] if i < len(actual) else None
            if want != got:
                raise SystemExit(
                    f"test.bt differs at line {i+1}\nExpected {want!r}\nReceived {got!r}"
                )
        raise SystemExit("test.bt output differs")
    seen = {line.partition(b" ")[0] for line in proc.stdout.splitlines()}
    if methods - seen:
        raise SystemExit(f"Method cases missing from stdout: {sorted(methods - seen)!r}")
    print(f"test.bt passed ({len(methods)} method cases, {len(expected)} output bytes)")


if __name__ == "__main__":
    main()
