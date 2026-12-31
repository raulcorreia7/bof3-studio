# Security policy

Report a vulnerability privately: open the repository's Security tab and choose
[Report a vulnerability](https://github.com/raulcorreia7/bof3-studio/security/advisories/new).
Do not open a public issue for it. Include the affected file or command and the steps to reproduce.
Do not attach game data.

## Scope

The studio server and desktop editor read untrusted project files, disc images, and HTTP/WebSocket requests. Crashes, out-of-bounds access, path traversal, unbounded memory use, and writes outside the workspace folder are in scope.

## Supported versions

The latest release and `main`.
