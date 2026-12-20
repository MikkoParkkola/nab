# The red proof workflow (MIK-11443 RED.1, RED.2)

`.github/workflows/red-proof.yml` proves that a red head (the first commit of a red-first PR, with only
its new tests) fails the way it was meant to, on one runner. A PR can then open at its green head and
link the run, instead of spending a full CI cycle on the red head.

## How to use it

Dispatch it from `main`, one run per test target, one run at a time. With shell variables holding the values:

```
gh workflow run red-proof.yml -R MikkoParkkola/nab --ref main \
  -f sha="$RED_SHA" -f features="$FEATURES" -f target="$TARGET" -f expected="$EXPECTED"
```

`RED_SHA` is the 40-digit sha of the red head. `FEATURES` is a comma list, or empty. `TARGET` is `lib`,
`bin:NAME` or `test:NAME`. `EXPECTED` holds the tests that must fail, one per line (in bash,
`EXPECTED=$'first\nsecond'`). Each name is the name exactly as libtest prints it for that target.

The run fails, with one reason line, when a control test fails too, a name matches nothing, the selection does
not compile, a test binary crashes, or no test ran. The run summary prints an excerpt of each expected test's
panic (its location and up to seven following lines); the run keeps nothing more, so when the excerpt cuts the
assertion values, run that one test on the red sha yourself. libtest on stable cannot tell an assertion from
any other panic, so the excerpt is how a reviewer judges it.

## The acceptance rule

A run counts as a red proof only when the run page names main as its branch and the workflow ref in the
summary ends in @refs/heads/main. Any other ref proves nothing: the verifier is then that ref's own file. The
summary also prints the git sha of the verifier, and the red sha it prints must be the red head of the PR
that cites the run.

## Limit

Honest red heads only. Test code that fakes libtest output, or that rewrites the verifier while running as the
same user, can mislead the decision, so a reviewer still reads the red diff and the printed panic messages.
