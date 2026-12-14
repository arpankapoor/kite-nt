test:
    cargo test --all-features

fmt:
    cargo +nightly fmt

docs:
    cargo doc --all-features --no-deps

clean:
    cargo clean

update:
    cargo upgrade
    prek autoupdate
    npx --yes actions-up --yes

# Create a local release commit and annotated tag.
release version="minor":
    ./scripts/release.sh "{{ version }}"
