#!/usr/bin/env bash
# Run in a disposable, writable source export inside the requested distro image.
set -euo pipefail
source packaging/native-target.sh
[[ ! -e .git && ! -e .jj && ! -e debian && ! -e "$output/$filename" ]] || {
    echo "Use a fresh source export and an empty output destination" >&2
    exit 1
}
mkdir -p "$output"
if [[ $format == deb ]]; then
    apt-get update
    apt-get install -y --no-install-recommends build-essential debhelper dpkg-dev \
        ca-certificates curl desktop-file-utils file git pkg-config python3 "${deb_build_deps[@]}"
else
    dnf install -y gcc gcc-c++ make rpm-build redhat-rpm-config ca-certificates \
        desktop-file-utils file findutils git-core gzip pkgconf-pkg-config python3 tar "${rpm_build_deps[@]}"
    command -v curl >/dev/null || dnf install -y curl-minimal
fi

# Use the project's pinned Rust version even when distro rustc is older.
rust_version=$(python3 - "$version" "${rust_version:-}" <<'PY'
import pathlib, sys, tomllib
manifest = tomllib.loads(pathlib.Path("Cargo.toml").read_text())
if manifest["workspace"]["package"]["version"] != sys.argv[1]:
    raise SystemExit("tag and Cargo workspace version disagree")
path = pathlib.Path("rust-toolchain.toml")
print(tomllib.loads(path.read_text())["toolchain"]["channel"] if path.exists() else sys.argv[2])
PY
)
[[ $rust_version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
work=$(mktemp -d)
export CARGO_HOME="$work/cargo" RUSTUP_HOME="$work/rustup" RUSTUP_TOOLCHAIN="$rust_version"
curl -fsSL --retry 3 https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-unknown-linux-gnu/rustup-init \
    -o "$work/rustup-init"
echo "b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55  $work/rustup-init" | sha256sum -c -
chmod +x "$work/rustup-init"
"$work/rustup-init" -y --no-modify-path --profile minimal --default-toolchain "$rust_version"
export PATH="$RUSTUP_HOME/toolchains/$rust_version-x86_64-unknown-linux-gnu/bin:$PATH"
rustc --version
cargo --version

# Keep any checked-in vendor/ patches. Cargo emits relative paths so this
# configuration works inside the unpacked RPM source archive as well.
mkdir -p .cargo
test ! -e .cargo/config.toml
cargo vendor --respect-source-config --locked --versioned-dirs cargo-sources > "$work/vendor.toml"
cp "$work/vendor.toml" .cargo/config.toml
export CARGO_NET_OFFLINE=true
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(stat -c %Y Cargo.lock)}"
if [[ $format == deb ]]; then
    cp -r packaging/debian debian
    cp LICENSE debian/copyright
    cat > debian/changelog <<CHANGELOG
$name ($version-$revision) unstable; urgency=medium

  * Package upstream release $version for $target.

 -- Yan Li <Yusyuriv@users.noreply.github.com>  $(date -u -R -d "@$SOURCE_DATE_EPOCH")
CHANGELOG
    export DEB_BUILD_OPTIONS=noautodbgsym
    dpkg-buildpackage -nc -b -us -uc
    package="../$filename"
else
    mkdir -p "$work/SOURCES"
    tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 \
        --transform="flags=r;s,^\\.,$name-$version," -czf "$work/SOURCES/$name-$version.tar.gz" .
    rpmbuild -bb --define "_topdir $work" --define "upstream_version $version" \
        --define "dist .fc$VERSION_ID" "packaging/$name.spec"
    package="$work/RPMS/x86_64/$filename"
fi
install -m644 "$package" "$output/$filename"
