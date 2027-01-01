# Security Policy

This is an independent fork of [mediasoup](https://github.com/versatica/mediasoup). This policy only applies to the code in this repository.

## Supported Versions

This fork is not published in NPM nor in crates.io, so security fixes are only applied to the `main` branch. Please check that the problem also happens with its latest commit before reporting it.

## Reporting a Vulnerability

**Do not report vulnerabilities in public issues, pull requests or discussions.**

Report them privately [in GitHub](https://github.com/satoren/mediasoup/security/advisories/new) ("Report a vulnerability" in the "Security" tab of this repository).

Please include as much of this as possible:

- The commit in use, and whether it is with the Node.js or the Rust library.
- Operating system, architecture and Rust version.
- What an attacker can achieve, and what they need for it. For example, whether it is enough to send packets to a listening port, or an established transport is required.
- Steps to reproduce it, or a proof of concept.
- Whether it also happens with the original mediasoup, if you know it.

The Worker runs in the process of the application, so core dumps may contain secrets and media of its users. Do not attach them unless they come from a test environment.

## Vulnerabilities in Other Projects

- **Original mediasoup:** Do not report problems of this fork to its authors. If the problem also happens with the original one, report it to them as well, in private.
- **Dependencies:** Report the problem to the maintainers of the dependency. Report it here too if this fork must do something about it, such as updating it or not using the affected feature.
