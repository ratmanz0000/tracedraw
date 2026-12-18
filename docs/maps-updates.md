# Maps Windows update channel

The Windows x86-64 desktop build checks the
[Maps release](https://github.com/ratmanz0000/tracedraw/releases/tag/maps-windows)
in ratmanz0000/tracedraw. Help > Updates and the existing opt-in daily
check use the same endpoint. Store-managed copies retain their store
policy. Other platforms retain their current channels.

## First installation

A branch push does not replace the downloadable ZIP. An older executable
still contains its original updater. After the first numbered Maps ZIP is
published, close the old copy, extract the new executable and start it once.
Subsequent numbered Maps builds can offer in-place updates with the user's
approval. This ZIP is unsigned. It is not a setup executable.

## Release contract

The Maps workflow publishes from main. It passes the workflow run and
attempt numbers to the Rust compiler as TRACEDRAW_MAPS_BUILD. The notes
must contain exactly one Maps version line and one ZIP SHA-256 line.
For example, a build for 0.60.2 in run 72, attempt 1 uses
`Maps version: 0.60.2-maps.72.1`. A higher application version takes
precedence. For equal application versions, compare the run and attempt
numerically. The original unnumbered package is never offered as newer.

Only the exact maps-windows tag, release page and
`TraceDraw-maps-windows-x86_64.zip` URL on this fork are accepted. The
updater rejects draft releases, conflicting metadata and mismatched
digests. It verifies the downloaded bytes before replacement. The hash
checks integrity against the release metadata and does not provide an
independent publisher signature. The Maps build uses the portable ZIP
replacement path even when there is no portable settings directory.
A setup installation without the Maps build marker can download the
archive but cannot execute it as a setup program.

## Verification without publishing

The parser tests in apps/tracedraw/src/updates/maps.rs cover version
ordering, invalid URLs, missing metadata and package types. The ignored
verify_downloaded_maps_zip test accepts a local directory supplied as
TRACEDRAW_MAPS_TEST_DIR with live.json from the GitHub release API and
the corresponding ZIP. It verifies the digest and reads the single
tracedraw.exe entry without launching it. With legacy metadata it injects
only a test version line into a local copy for the numbered-release test.

Before promotion, verify the first numbered build with an older and an
equal build in a disposable Windows folder. Confirm that the old copy
offers the update, the equal copy does not, and settings survive restart.
A successful parser test does not establish that a public upgrade has
already happened.
