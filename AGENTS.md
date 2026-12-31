# Project context

## Development environment (NixOS only)

Use the standalone environment pinned by `devenv.nix`, `devenv.yaml`, and
`devenv.lock`. Run development commands with `devenv shell -- <command>`;
consult `README.md` and the scripts in `devenv.nix` for the appropriate checks.
`devenv test` checks the environment only and does not replace application tests.
The retained `flake.nix` is for packaging/integration; use devenv for development.
