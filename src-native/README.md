# Earlier Windows application reference

This directory contains the earlier account-based WebRTC/lowlat application
while reusable media/platform backends and validation fixtures are extracted.
It is not the Windows product of this branch. Its Win32 GUI, account flows and
protocol adapters are being retired; reusable decoder, audio, input and platform
capabilities must be preserved before removing their former consumers.

Use the independent Iced client in [client/](../client/README.md) and the
EvoParseq host in [host/](../host/README.md). Their production dependency graphs
do not import this application. See the [root README](../README.md) for pairing,
GitHub CI artifacts and current functionality, and the
[refactor audit](../docs/BRANCH_REFACTOR.md) for the remaining extraction work.

Builds, compiled tests and Clippy run in GitHub CI only. Historical local-build
and packaging commands for this application are not current setup instructions.
