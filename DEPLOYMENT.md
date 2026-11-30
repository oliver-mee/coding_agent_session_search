# CASS deployment

Keep main aligned with upstream main and ome/deploy based on the upstream release. Record the carried commits in [PATCHES.md](PATCHES.md) and use an annotated ome-version-number tag for the deployed build.

Build on an Apple Silicon Mac from the exact pushed tag with the pinned toolchain and lockfile. Run the targeted tests listed with the carried changes and build the executable with `cargo build --locked --release --bin cass`. Record the tag, commit, build host and binary SHA-256 in the deployment receipt.

Use the operating-cass runbook to locate the live wrapper, executable, writer lock, and canonical archive. Verify the candidate and its checksum before replacing the installed executable. Complete active CASS maintenance first. Retain the prior binary and make the replacement atomically on the installed volume. Confirm the installed hash and run keyword and semantic-only smoke searches through the normal wrapper. Restore the prior executable if post-install checks fail.

Archive repair is a separate operation with verified source evidence and a private receipt of the exact changes. The public fork contains synthetic fixtures and release procedure.
