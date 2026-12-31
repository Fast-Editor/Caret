# Keel

**Prove what a code change can't break — and report the evidence, stamped with its trust base.**

Keel runs an *evidence ladder* for one revision of a repo and emits a single
markdown report you can read, attach to a PR, or gate CI on. It does **not**
claim your code is "correct." It separates what was *proved* from what was
*observed* from what is *still unresolved*, and it tells you, for every claim,
exactly what you have to trust for it to hold.

```
$ keel run --repo ./my-service
# 🔎 Keel report — my-service
## Verdict: 🟢 PASS
### R2 — proved about the model
| Property      | Claim                                   | Status     | Trust base |
| fixed_safe    | expired sessions are never served       | ✅ checked | propext    |
### R3 — implementation checks
| unit tests    | npm test                                | ✅ pass    |
## Unresolved obligations
None.
```

## Why

Testing shows the presence of behavior on the inputs you tried. A proof shows a
property holds across *all* states of a model. Neither alone answers *"what could
this change break, and what can we still prove holds?"* — you need both, plus an
honest ledger of the gap between the model and the code. Keel is that ledger.

The hard-won lesson baked into Keel: **you do not model every function.** You
state the few cross-cutting *invariants* a system must never violate, prove those
about a small model, check the implementation against them, and report coverage
and assurance separately. Modeling everything is person-years of work and goes
stale on the next commit; stating invariants is what actually finds bugs.

## The evidence ladder

Every row in a Keel report sits on a rung, and carries a provenance triple
`(revision · property · trust-base)`:

| Rung | What it is | How Keel checks it |
| --- | --- | --- |
| **R0 / R1** | reproduced regression / observed behavior | `behavior:` commands (traces, diffs) |
| **R2** | a property **proved about a model** | `lake build` on a Lean project, trust base read from `#print axioms` |
| **R3** | a check **about the implementation** | `checks:` commands (tests, typecheck, lint) |
| **obligations** | what is *not* resolved | failed checks, unproven properties, model↔code gaps |

Keel never silently promotes a claim up the ladder. If a declared property has no
`#print axioms` line in the build output, Keel reports it **missing** and fails —
it will not tell you something is proved when the proof isn't there.

## Install / run

Zero runtime dependencies — just Node ≥ 18 (and, for R2, the Lean toolchain
[`elan`](https://github.com/leanprover/elan) on `PATH`).

```bash
git clone https://github.com/Fast-Editor/keel
node keel/bin/keel.mjs --help
# or link it:
npm link ./keel      # then: keel run
```

### Commands

```
keel run   [--config <path>] [--repo <dir>] [--out <file>]
           [--post owner/repo#N] [--lean-path <dir>] [--quiet]
keel init  [--repo <dir>]     scaffold a starter keel.yaml
keel schema                   print the keel.yaml JSON schema
```

`keel run` exits **non-zero** when the verdict is FAIL, so it drops straight into
CI. `--post owner/repo#N` publishes the report as a PR review via the `gh` CLI.
`--lean-path` prepends a directory to `PATH` for the Lean build (useful when Lean
isn't installed via elan).

## The adapter: `keel.yaml`

Keel is a generic engine plus a thin per-repo adapter. The adapter is one file:

```yaml
version: 0
name: agentcast
invariant: "After a session expires (now >= expiresAt, not kept), no read path returns its content."

model:                       # R2 — Lean proofs (optional)
  dir: verification
  build: lake build
  properties:
    - name: fixed_safe       # the trailing identifier of a theorem
      kind: proved           # proved | witness
      claim: "A read-time expiry guard never serves an expired session."

checks:                      # R3 — implementation checks
  - name: unit tests
    run: npm test
  - name: typecheck
    run: npm run typecheck

behavior: []                 # R0/R1 — optional trace/diff commands
```

`keel init` writes a starter; `keel schema` prints the full JSON schema.

### How R2 trust bases are read

Keel runs your `build` command in `model.dir`, then for each declared property it
scans the output for Lean's own axiom report. End your Lean file with one line per
property:

```lean
#print axioms fixed_safe   -- => 'fixed_safe' depends on axioms: [propext]
```

Keel turns that into the **trust base** column. `does not depend on any axioms`
becomes `no axioms` (the strongest result); a property with no such line is
reported `missing` and fails the run — because Keel can't vouch for what the
build didn't print.

## Trust model (read this)

- R2 proves things **about a Lean model, not your code.** The report's value is
  only as good as how faithfully the model abstracts the implementation. Keel
  makes that gap explicit; it does not close it. State your abstraction
  assumptions next to the invariant.
- R3 checks run **your** commands. Keel reports their exit status; it does not
  judge whether your tests are adequate.
- A 🟢 PASS means *"these properties are proved about the model, these checks
  pass, at this revision, under these trust bases."* It is a scoped claim, not a
  certificate of correctness.

## Worked examples

- [`examples/agentcast/keel.yaml`](examples/agentcast/keel.yaml) — a session-sharing
  service (TypeScript / Cloudflare Workers) whose Lean model proves *"an expired
  session is never served"* and whose fix is checked by `npm test` + `tsc`.
- [`examples/self/keel.yaml`](examples/self/keel.yaml) — Keel checking itself; used
  by `npm run selfcheck` and CI.

See [`docs/METHOD.md`](docs/METHOD.md) for the coverage-vs-assurance rationale and
why "model the invariants, not every function."

## Development

```bash
npm test          # 24 unit tests (yaml parser, config, axiom parsing, verdict logic)
npm run selfcheck # keel runs its own green ladder
```

## License

MIT
