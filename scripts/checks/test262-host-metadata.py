import json
from pathlib import Path
import sys


def fail(message: str) -> None:
    raise SystemExit(f"error: {message}")


metadata = json.loads(Path(sys.argv[1]).read_text())
packages = {package["name"]: package for package in metadata["packages"]}

expected_packages = {
    "quickjs-oxide", "quickjs-oxide-web-host",
    "quickjs-oxide-host", "quickjs-oxide-cli", "quickjs-oxide-rt-cli",
    "quickjs-oxide-web", "quickjs-oxide-test262",
    # The engine (#122) and the regular-expression engine and Unicode
    # tables it uses.
    "quickjs-oxide-core",
    "quickjs-oxide-regexp",
}
if set(packages) != expected_packages:
    fail("workspace package set drifted from the reviewed engine/app split")
# Candidate A: providers depend on the complete engine (or core directly for
# runtime-only builds), never the reverse. The root crate's edges are to the
# core and the regular-expression crate; the core's single edge is to the
# regular-expression crate, which depends on nothing.
expected_dependencies = {
    "quickjs-oxide": {"quickjs-oxide-core", "quickjs-oxide-regexp"},
    "quickjs-oxide-host": {"quickjs-oxide-core", "quickjs-oxide"},
    "quickjs-oxide-web-host": {"quickjs-oxide"},
    "quickjs-oxide-cli": {"quickjs-oxide", "quickjs-oxide-host"},
    "quickjs-oxide-rt-cli": {"quickjs-oxide-core", "quickjs-oxide-host"},
    "quickjs-oxide-web": {"quickjs-oxide-core", "quickjs-oxide", "quickjs-oxide-web-host"},
    "quickjs-oxide-test262": {"quickjs-oxide", "quickjs-oxide-host"},
    "quickjs-oxide-core": {"quickjs-oxide-regexp"},
    "quickjs-oxide-regexp": set(),
}
for name, expected in expected_dependencies.items():
    actual = {
        dependency["name"] for dependency in packages[name]["dependencies"]
        if dependency.get("kind") != "dev" and dependency.get("path") is not None
    }
    if actual != expected:
        fail(f"{name} production dependencies violate candidate A: {sorted(actual)}")

engine = packages["quickjs-oxide"]
if engine["features"].get("default") != ["compiler", "typescript"]:
    fail("engine and embedding defaults must exclude Test262")
if engine["features"].get("test262-host") != ["compiler"]:
    fail("engine Test262 feature must be an opt-in internal capability")
runner_package = packages["quickjs-oxide-test262"]
runner = [target for target in runner_package["targets"] if target["name"] == "run-test262"]
if len(runner) != 1:
    fail("runner package must own exactly one run-test262 target")
runner_dependencies = [d for d in runner_package["dependencies"] if d["name"] == "quickjs-oxide"]
if len(runner_dependencies) != 1 or runner_dependencies[0]["features"] != ["test262-host"]:
    fail("runner must explicitly enable the Test262 host")
# The CLI linker setup is outside the runner's graph. The core's image ABI
# build script and its inputs are covered by the fingerprint's core tree.
workspace_root = Path(metadata["workspace_root"])
allowed_build_scripts = {
    "quickjs-oxide-cli": workspace_root / "apps/cli/build.rs",
    "quickjs-oxide-rt-cli": workspace_root / "apps/cli-rt/build.rs",
    "quickjs-oxide-core": workspace_root / "core/build.rs",
}
for package in packages.values():
    for target in package["targets"]:
        if "custom-build" not in target.get("kind", []):
            continue
        allowed = allowed_build_scripts.get(package["name"])
        if Path(target["src_path"]) != allowed:
            fail(f"unreviewed custom build target for {package['name']}: {target['src_path']}")
    for dependency in package["dependencies"]:
        if dependency.get("path") is not None and dependency["name"] not in expected_packages:
            fail("unreviewed path dependency is outside engine fingerprint coverage")
for name, expected in {
    "quickjs-oxide": {
        "atomics_wait",
        "checked_string_construction",
        "embedding_api",
        "json_stack_depth",
        "main_thread_stack_probe",
        "parser_stack_depth",
        "rust_only",
        "script_image",
        "spread_operand",
        "ui_compiler",
        "ui_fuzzer",
        "ui_host_conformance",
        "ui_packages",
        "ui_replacement",
        "ui_style",
        "unsupported_diagnostics",
    },
    "quickjs-oxide-cli": {"cli", "oracle", "qjsc", "qjsc_ui"},
    "quickjs-oxide-rt-cli": {"rt_cli"},
}.items():
    targets = [t for t in packages[name]["targets"] if t.get("kind") == ["test"]]
    if {t["name"] for t in targets} != expected or any(t.get("required-features") for t in targets):
        fail(f"{name} must retain its ungated Cargo integration targets")

rt_cli = packages["quickjs-oxide-rt-cli"]
for dep in rt_cli["dependencies"]:
    if dep["name"] in {"quickjs-oxide-core", "quickjs-oxide-host"}:
        if dep["uses_default_features"] or dep["features"]:
            fail(f"quickjs-oxide-rt-cli must disable default features on {dep['name']}")

web = packages.get("quickjs-oxide-web")
if web is None:
    fail("cargo metadata omitted the quickjs-oxide-web package")
engine_dependencies = [
    dependency
    for dependency in web["dependencies"]
    if dependency["name"] == "quickjs-oxide"
]
if len(engine_dependencies) != 1:
    fail("WASM wrapper must have exactly one quickjs-oxide dependency")
dependency = engine_dependencies[0]
if dependency["uses_default_features"] or set(dependency["features"]) != {"compiler", "ui"}:
    fail("WASM wrapper must disable default features and enable only compiler and ui (no dev-support feature)")

feature = '#[cfg(feature = "test262-host")]'


def require_gated(path: str, declarations: tuple[str | tuple[str, int], ...]) -> None:
    lines = Path(path).read_text().splitlines()
    for entry in declarations:
        declaration, expected = entry if isinstance(entry, tuple) else (entry, 1)
        matches = [index for index, line in enumerate(lines) if line == declaration]
        if len(matches) != expected:
            fail(
                f"{path} must contain exactly {expected} declaration(s): "
                f"{declaration.strip()}"
            )
        for index in matches:
            attributes = []
            cursor = index - 1
            while cursor >= 0 and lines[cursor].strip().startswith("#["):
                attributes.append(lines[cursor].strip())
                cursor -= 1
            if feature not in attributes:
                fail(f"{path} must gate {declaration.strip()} with test262-host")


require_gated('apps/cli/tests/oracle/main.rs', ('mod test262_host_gc;', 'mod test262_is_html_dda;'))
require_gated('src/engine/api/core/mod.rs', ('pub mod test262;',))
require_gated('src/engine/api/core/compile.rs', ('pub(crate) fn run_agent_script(',))
require_gated('src/engine/api/core/context.rs', ('    pub fn install_test262_host(&mut self) -> Result<ObjectRef, RuntimeError> {',))

gate = Path("scripts/test262/test-test262.sh").read_text()
if "-p quickjs-oxide-test262 --bin run-test262" not in gate:
    fail("central Test262 gate must build run-test262 with test262-host")
if gate.count("${TEST262_RUNNER+x}") != 1 or "runner_override" in gate:
    fail("central Test262 gate must retire external runner overrides")
if "QUICKJS_OXIDE_TEST262_ENGINE_SEMANTICS_SHA256=$workspace_engine_semantics_sha256" not in gate:
    fail("central Test262 gate must bind the workspace fingerprint at compile time")
if 'runner=$runner_dir/run-test262' not in gate or 'cp -p -- "$built_runner" "$runner"' not in gate:
    fail("central Test262 gate must execute a private authenticated runner copy")
if '--verify-runner-provenance "$workspace_engine_semantics_sha256"' not in gate:
    fail("central Test262 gate must verify the compiled runner fingerprint")
if "run-test262 accepted a stale engine semantics fingerprint" not in gate:
    fail("central Test262 gate must probe that stale fingerprints are rejected")
if "engine_semantics_source" in gate or "--commit" in gate:
    fail("central Test262 gate must not resolve external commit state")
spec = Path("dev-support/test262/current.conf").read_text()
if "schema=test262-gate-v3" not in spec or "engine_semantics_source" in spec:
    fail("Test262 spec must be the stateless v3 schema")
if "full_tsv_body_sha256=" not in spec or "full_jsonl_body_sha256=" not in spec:
    fail("Test262 spec must pin the frozen full result bodies")

gc_gate = Path("scripts/quickjs/test-host-gc-reentrant-oracle.sh").read_text()
if "--features test262-host" not in gc_gate:
    fail("host GC differential must enable test262-host")

parity_gate = Path("scripts/checks/test-parity-slice.sh").read_text()
if parity_gate.count("--features test262-host") < 2:
    fail("parity slice must test and lint the Test262 host feature")

workflow = Path(".github/workflows/ci.yml").read_text()
if "./scripts/checks/check-test262-host-boundary.sh" not in workflow:
    fail("public fast CI must enforce the Test262 host boundary")
if "./scripts/test262/test-test262.sh --spec dev-support/test262/current.conf --runner-provenance" not in workflow:
    fail("public fast CI must authenticate the compiled Test262 runner")
if "--spec dev-support/test262/current.conf --focused" not in workflow:
    fail("public CI must replay the frozen focused Test262 vector")
