# Vendored Aurora Viewer crates

The network and protocol crates of [Aurora Viewer](https://github.com/Aurora-Viewer/Aurora-Viewer),
copied from commit `2e1d02ee4256d64de8453c069c0c41165d9381f6` (2026-12-21).
GPL-3.0-or-later; see `LICENSE`, `NOTICE.md` and `THIRD-PARTY-LICENSES.md`.
Marionette is derived from Aurora Viewer and is not affiliated with it.

Changes made for Marionette on 2026-12-22:

- `aurora-version`: takes its version from this workspace, and the HTTP user agent is `Marionette/<version>`.
- `aurora-net/src/login.rs`: the login channel is `Marionette`.
- `aurora-net/src/session.rs`: viewer statistics are only sent if a client fills them in; the UDP socket is awaited before
  its first packet, which was lost before and cost every login 5 s (worth offering upstream);
  the session timer runs every 100 ms instead of 25.
- `aurora-i18n`: only the English texts are kept.
- Examples and integration tests are left out. Unit tests that read other parts of Aurora's tree will not build.
