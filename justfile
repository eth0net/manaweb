# The whole workflow, so `just --list` beats remembering which toolchain each
# step wants. Every recipe is a plain command underneath.

db := env("MANAWEB_DATABASE", "manaweb.db")

[private]
default:
    @just --list

[private]
deps:
    @bun install

# every check CI runs that can run on one machine, and `engine-check`, which
# CI cannot run at all
[group('checks')]
check: rust deny audit spell prose compiler lexicons scanner engine-check ts

# the Rust side, needing nothing but a cargo toolchain
[group('checks')]
rust: fmt-check lint test

# format in place
[group('checks')]
fmt:
    cargo fmt --all

[private]
fmt-check:
    cargo fmt --all --check

# clippy, warnings denied as CI denies them
[group('checks')]
lint:
    cargo clippy --locked --all-targets --all-features -- -D warnings

# the Rust test suite, optionally filtered: `just test search`
[group('checks')]
test filter="":
    cargo test --locked --all-targets {{ filter }}

# spelling, at the version prek pins (needs prek)
[group('checks')]
spell:
    prek run --all-files typos

# advisories, licenses, duplicate versions and crate sources (needs cargo-deny)
[group('checks')]
deny:
    cargo deny --all-features check --deny warnings

# advisories against what `bun.lock` resolves (needs bun)
#
# `overrides` lifts a transitive its parent pins below the fix. The one
# waiver is zod, at 3 wherever atproto reaches it — todo(atproto).
[group('checks')]
audit: deps
    bun run audit

# prose said twice: a comment restating a doc, or a doc another (needs bun)
[group('checks')]
prose: deps
    cd tools/prose-check && bun run check

# components the React Compiler skipped, against the ones it is allowed to
# (needs bun)
[group('checks')]
compiler: deps
    cd tools/compiler-check && bun run check

# Deliberately outside `check`: it asks whether our search agrees with the
# syntax we borrowed, which is a question about the implementation rather than
# about a commit, and it needs their service to answer.
[doc("hold our search to Scryfall's answers (needs bun, network, a catalog)")]
[group('checks')]
scryfall-search: deps
    cd tools/scryfall-check && bun run check

# Out of `check` for a reason of its own: one half reads a built catalog and
# the other the cache behind it, neither of which CI has a way to make.
[doc('hold the import fixtures to the catalog and to the seed behind one (needs bun, a catalog, a card cache)')]
[group('checks')]
fixtures: deps
    cd tools/fixture-check && bun run check
    cd tools/fixture-gen && bun run gen --check

# The crate is split out to reach targets CI's test job does not, and a hash
# that differed on one of them would retrieve nothing and say nothing.
[doc('hold a wasm build of the scanner to what a native one answers (needs bun, the wasm32 target)')]
[group('checks')]
scanner: deps
    cd tools/scanner-check && bun run check

# validate the lexicons against atproto's own implementation (needs bun)
[group('checks')]
lexicons: deps
    cd tools/lexicon-check && bun run check
    cd tools/lex-gen && bun run gen --check

# RUSTFLAGS is passed rather than left to the environment: what ships has to
# be the plain build, since nothing feature-detects `simd128` in a browser.
# The remap takes the sysroot out of the panic locations `core` carries, which
# are absolute — it is what makes the output the same on two machines rather
# than one, and keeps the build machine's username out of a file we serve.
[private]
engine-build:
    RUSTFLAGS="--remap-path-prefix=$(rustc --print sysroot)=/rust" cargo rustc -q -p manaweb-scanner --target wasm32-unknown-unknown --profile wasm --crate-type cdylib

[doc('rebuild the engine the client ships (needs the wasm32 target)')]
[group('dev')]
engine: engine-build
    cp target/wasm32-unknown-unknown/wasm/manaweb_scanner.wasm web/src/scan/engine.wasm

# todo(container): a pinned build environment puts this back in CI, and is
# worth it for a stable build either way — `docs/scanner.md`.
#
# Nobody can read the committed engine, so what stands in for reading it is
# rebuilding it. One machine's answer only: a build host this hasn't run on
# lands elsewhere, so it belongs on the way out of a checkout rather than in
# CI — `docs/scanner.md`. A compiler or a crate version that has moved fails
# it, which is not a false alarm: the committed bytes are then what an older
# one produced. `just engine` settles either, as its own commit — except at a
# release, which rebuilds first, so the check it runs after answers for that.
[doc('hold the committed engine to what this source builds (needs the wasm32 target)')]
[group('checks')]
engine-check: engine-build
    cmp target/wasm32-unknown-unknown/wasm/manaweb_scanner.wasm web/src/scan/engine.wasm

# prek's own installer, which reads the hook types out of `prek.toml`. Here
# because `just --list` is the index, and a contributor who has to be told the
# command separately is one the index failed.
[doc('install the git hooks (needs prek)')]
[group('dev')]
hooks:
    prek install
    # Per-clone, so it cannot be committed: a reformat is a commit `git blame`
    # should pass over, and GitHub reads the file by name without being told.
    # Unset where the file is absent — blame is fatal when this names nothing,
    # which every checkout older than it would otherwise hit.
    @if [ -f .git-blame-ignore-revs ]; then \
        git config blame.ignoreRevsFile .git-blame-ignore-revs; \
    else \
        git config --unset blame.ignoreRevsFile || true; \
    fi

# The drawing is the source and every appearance is a row of four colors in
# it, so a raster is composed rather than drawn — see `docs/roadmap.md`.
[doc('rewrite the app icons and favicons from icon.svg (needs bun)')]
[group('dev')]
write-icons: deps
    cd tools/icons && bun run icons

[doc('rewrite the generated import fixture from its seed (needs bun, a card cache)')]
[group('dev')]
write-fixtures: deps
    cd tools/fixture-gen && bun run gen

# rewrite the record types the client reads records with (needs bun)
[group('dev')]
write-lexicon-types: deps
    cd tools/lex-gen && bun run gen

# lint, typecheck and test every TypeScript in the repo, then build the
# client. The tools import the client's own modules, so one scope covers both.
[doc('lint, typecheck and test the TypeScript (needs bun)')]
[group('checks')]
ts: deps
    bun run check

# Both default to loopback; pass 0.0.0.0 to either to reach it from a phone.
[doc('export the catalog and serve it for local development')]
[group('dev')]
serve bind="127.0.0.1:8080" hashes="scryfall/hashes":
    MANAWEB_DATABASE={{ db }} MANAWEB_BIND={{ bind }} MANAWEB_HASHES={{ quote(hashes) }} cargo run -p manaweb-appview

# Restarts the server on a Rust change, which is about three seconds warm.
# Worth it for routes and for what the server hands back; a change to what
# the catalog holds wants `build-catalog` and a test, not a restart.
# `cargo-watch` is in maintenance — swap the command for `watchexec -r -e rs`
# if its filtering gets in the way.
[doc('serve, and restart it whenever the Rust changes')]
[group('dev')]
watch bind="127.0.0.1:8080" hashes="scryfall/hashes":
    cargo watch -w crates -s {{ quote("just serve " + quote(bind) + " " + quote(hashes)) }}

# `hosts` names what a tunnel answers on, and what `any` costs, is in
# `docs/configuration.md`.
[doc("the client's dev server, fetching the catalog from `just serve`")]
[group('dev')]
serve-client host="127.0.0.1" hosts="": deps
    cd web && MANAWEB_DEV_HOSTS={{ quote(hosts) }} bun run dev --host {{ quote(host) }}

# Pulls at Scryfall's own 100ms and keeps every image, so a rebuild costs the
# hashing rather than the download. Hours the first time, minutes after.
[doc('pull the artwork images the scanner index is built from (~4GB)')]
[group('dev')]
pull-art dir="scryfall/art":
    cargo run --release -p manaweb-artwork -- pull {{ db }} {{ dir }}

# Keeps what it hashed last time, so a set released since costs its own
# images. The whole set is about twenty minutes.
[doc('hash the pulled artwork into the store the export publishes from')]
[group('dev')]
hash-art dir="scryfall/art" out="scryfall/hashes":
    cargo run --release -p manaweb-artwork -- hash {{ db }} {{ dir }} {{ out }}

# What the index retrieves once a query has been through what a camera does to
# an artwork. Reads whatever `pull-art` has fetched so far.
[doc('report what a degraded query retrieves from the artwork index')]
[group('dev')]
measure-art dir="scryfall/art":
    cargo run --release -p manaweb-artwork -- measure {{ db }} {{ dir }}

# Scryfall's own image of a card is the capture nothing is wrong with, so
# these are the ceiling a photograph is scored against. A minute of pulling.
[doc('pull whole-card images to photograph and to score against')]
[group('dev')]
photo-cards dir="scryfall/cards" each="60":
    cargo run --release -p manaweb-artwork -- cards {{ db }} {{ dir }} {{ each }}

# Where the artwork sits on each shape of card, read out of what `photo-cards`
# and `pull` already fetched. Seconds, and the source of `photo::BOXES`.
[doc('measure the art box of every card shape')]
artbox art="scryfall/art" cards="scryfall/cards":
    cargo run --release -p manaweb-artwork -- artbox {{ db }} {{ art }} {{ cards }}

# Which printing a photograph names, which is the question `measure-art` does
# not ask. Each file is named for what it shows: `crates/artwork/src/photo.rs`.
[doc('score a directory of card photographs against the published store')]
[group('dev')]
photos dir="scryfall/cards" store="scryfall/hashes":
    cargo run --release -p manaweb-artwork -- photos {{ db }} {{ dir }} {{ store }}

# Which check refused each frame, and what another threshold would have made
# of the same ones. What it answered once is `docs/scanner.md`. No database:
# it asks the detector about a directory and nothing else.
[doc('tally what the detector refuses over a directory of frames')]
[group('dev')]
refusals dir="photos" step="10":
    cargo run --release -p manaweb-artwork -- refusals {{ dir }} {{ step }}

# sync the card cache from Scryfall (~78MB), or from a file already on disk
[group('dev')]
sync-cards file="":
    cargo run --release -p manaweb-core --example sync -- {{ db }} {{ file }}

# build the client artifact and report its size, writing it to a directory
[group('dev')]
build-catalog dir="" hashes="":
    cargo run --release -p manaweb-core --example catalog -- {{ db }} {{ dir }} {{ hashes }}

# `goat` holds the session and does the writing; the recipe only says what.
[doc('seed a dev account with the fixture records (needs bun and goat)')]
[group('dev')]
seed handle dir="fixtures/records": deps
    cd tools/seed && bun run seed {{ handle }} {{ dir }}

# Needs a deployment rather than a checkout, which is why it is not in `check`.
[doc('fetch a deployed client metadata document and hold it to its own URL')]
[group('deploy')]
verify-oauth url="https://manaweb.app/oauth/client-metadata.json":
    cargo run --release -p manaweb-objects --bin manaweb-verify -- oauth {{ url }}

# The same upload the server runs after a refresh, so a bug in it cannot wait
# for the weekly job to show itself. Credentials come from the environment.
[doc('upload the catalog the manifest names to its bucket')]
[group('deploy')]
upload prefix="catalog" dir="catalog":
    cargo run --release -p manaweb-objects --bin manaweb-upload -- {{ prefix }} {{ dir }}

# Needs the bucket's custom domain, whose CORS and cache rules are set in
# Cloudflare rather than on an object, so a checkout cannot answer for them.
[doc('fetch a deployed catalog and hold it to the headers a client needs')]
[group('deploy')]
verify-catalog origin="https://static.manaweb.app/catalog":
    cargo run --release -p manaweb-objects --bin manaweb-verify -- catalog {{ origin }}

[private]
unbump:
    git checkout -- Cargo.toml Cargo.lock web/src/scan/engine.wasm
    @echo "release stopped; the bump and the module are put back"
    @exit 1

# The manifest is the one place a version is written; CI holds the tag to it.
# The title is an argument because it was a default before, and a default
# nobody edits is how v0.6.0 and v0.7.0 came to be named after themselves.
[doc('bump the version, check, commit and tag it: `just release 0.8.0 "What it is for"`')]
[group('deploy')]
release version title body="":
    @test -z "$(git status --porcelain)" || { echo "tree is dirty"; exit 1; }
    # Ahead of the bump: afterwards a module that had already drifted reads
    # the same as one the bump moved, and only this order refuses the first.
    just engine-check
    awk '!done && /^version = / { sub(/=.*/, "= \"{{ version }}\""); done = 1 } 1' \
        Cargo.toml > Cargo.toml.next && mv Cargo.toml.next Cargo.toml
    # A bump moves the module sometimes and not others — `docs/scanner.md`.
    # Without this, `check` refuses those releases and passes the rest.
    just engine || just unbump
    # Everything from the bump down is undone rather than left half applied:
    # a bumped manifest beside the previous module is what line one refuses.
    cargo check --quiet --all-targets || just unbump
    just check || just unbump
    git add Cargo.toml Cargo.lock web/src/scan/engine.wasm
    # Nothing to commit where the manifest already reads this, which is the
    # normal shape when the bump landed with the work.
    @git diff --cached --quiet || git commit -s -m "chore: {{ version }}"
    # `quote` rather than bare interpolation: a message goes through a shell on
    # its way to the tag, so a backtick or a `$` in one would run.
    @if [ -n {{ quote(body) }} ]; then \
        git tag -as v{{ version }} -m {{ quote(title) }} -m {{ quote(body) }}; \
    else \
        git tag -as v{{ version }} -m {{ quote(title) }}; \
    fi
