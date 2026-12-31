# Shared by the builder and the clean installation check. Run inside the target image.
if (( $# != 4 )) || [[ ! $2 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ || $4 != /* ]]; then
    echo "usage: $0 deb|rpm X.Y.Z TARGET /absolute/output" >&2
    exit 2
fi
format=$1 version=$2 target=$3 output=$4
source /etc/os-release
source packaging/native.conf
case "$format:$target:$ID:$VERSION_ID:$(uname -m)" in
    deb:debian13:debian:13:x86_64|deb:ubuntu2604:ubuntu:26.04:x86_64)
        export DEBIAN_FRONTEND=noninteractive
        revision="1+$target"
        filename="${name}_$version-${revision}_amd64.deb"
        ;;
    rpm:fedora44:fedora:44:x86_64|rpm:fedora45:fedora:45:x86_64)
        revision="1.fc$VERSION_ID"
        filename="$name-$version-$revision.x86_64.rpm"
        ;;
    *)
        echo "Unsupported native target or image mismatch: $format $target on $PRETTY_NAME $(uname -m)" >&2
        exit 2
        ;;
esac
