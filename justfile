style-check:
	cargo check --all --bins --tests --benches
	cargo fmt -- --check --config use_try_shorthand=true
	cargo clippy --all-features --bins --examples --tests --benches -- -W clippy::all -W clippy::pedantic -D warnings

license-check:
	cargo about generate LICENSES/third-party.hbs --all-features --locked --threshold 0.85 --fail -o LICENSES/third-party.md
	git diff --exit-code LICENSES/third-party.md
