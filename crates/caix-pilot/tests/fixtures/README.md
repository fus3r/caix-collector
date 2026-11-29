# Pilot parity fixtures

The retired Python reference produced these golden fixtures on 2026-11-26.
`ed25519.pem` is a public test-only private key generated for a synthetic export.
`install_id.txt` records the identity computed from it by the reference.
`signed-export.json` is the complete signed document and `signed-payload.json`
contains the exact bytes covered by its signature, with no trailing newline.
The fixture retains the methods hash from when it was signed.

`float-input.json` contains 1,039 finite float cases from the former parity test,
including its fixed edge cases, seeded values, and halfway significands.
`float-canonical.json` is the reference's exact canonical output for that input.
