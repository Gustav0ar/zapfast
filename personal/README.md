# Restore the personal ZapFast build

ZapFast 0.23.0 for Linux (rebased onto upstream
[5497eb19](https://github.com/crmne/zapfast/commit/5497eb19c45077a015f2f98c194b49f495070de6)),
built on 2027-01-01. The application commit is
[3b8547eb](https://github.com/Gustav0ar/zapfast/commit/3b8547eb553a537a00e848a997ad6a8921f2b9a6).
The backup adds only this guide and the Wayland file drag patch from
[PR #667](https://github.com/crmne/zapfast/pull/667).

The app expects a sibling checkout named `zapfast-winit-drag`. Start in an
empty directory with GitHub CLI, Git, Rust and the Linux build dependencies
installed. Run these commands in Bash.

```bash
set -e
gh repo clone Gustav0ar/zapfast zapfast --no-upstream -- --branch personal --single-branch
gh repo clone crmne/winit zapfast-winit-drag --no-upstream -- --no-checkout
git -C zapfast-winit-drag switch --detach 6da77fa582d4945fc5f0843e835cee8a963c1789
git -C zapfast-winit-drag apply --index < zapfast/personal/winit-wayland.patch
test "$(git -C zapfast-winit-drag write-tree)" = 84e15e8ef51fd2d416fbfb6a13278d25263b4e27
cd zapfast
git switch --detach 3b8547eb553a537a00e848a997ad6a8921f2b9a6
cargo build --release --locked --bin zapfast
```

The executable is `target/release/zapfast`. The original installed binary had
SHA-256 `517d48d689949ae283cd1f8a2392c258a378041930140b0779c45fbe2d9d299c`.
Toolchain and system library changes can affect the binary hash.

The patch restores the source tree of local winit commit
`f18197e70b25fbd67caa4e6609a757b9a07065c9`. It stays staged in the
sibling checkout. The source backup excludes account data, chats and settings.
