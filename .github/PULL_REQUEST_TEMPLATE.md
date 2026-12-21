## Summary

<!-- Briefly describe what changed and why. -->

## Verification Checklist

- [ ] `cd runtime && npm run check`
- [ ] `cargo fmt --check`
- [ ] `cargo clippy --all-targets --locked -- -D warnings`
- [ ] `cargo test --locked`
- [ ] `pwsh -File package.ps1` and `.\plugin\bin\agy-ptc.exe doctor` (if runtime, packaging, or supervisor changed)
- [ ] Guarded contracts updated together if applicable (`docs/adr/0001-module-dependency-direction.md`, `tests/snapshots/tools_list.json`, `doc_facts` docs, `package.ps1` `$installFiles`)

## Notes

<!-- Optional: breaking changes, trade-offs, or follow-up items. -->
