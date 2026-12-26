#!/usr/bin/env bash
# Exercise the actual publication step without credentials, GitHub or an installed gh.
set -euo pipefail
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
sed -n '/^      - name: Publish the versioned release$/,$p' .github/workflows/build.yml |
    sed '1,/^        run: |$/d; s/^          //' > "$root/publish"
test -s "$root/publish"
mkdir "$root/bin"
for tool in cmp sha256sum awk sort tail cut jq; do
    ln -s "$(command -v "$tool")" "$root/bin/$tool"
done

cat > "$root/stub" <<'STUB'
GH_REPO=fixture/receiver
GITHUB_SHA=abc
GITHUB_REF=refs/heads/main
VERSION=2.24.0
VERSION_LABEL=2.24
if [[ "$scenario" == off_main_tag ]]; then GITHUB_REF=refs/tags/v2.24.0; fi

gh() {
    case "$1 $2" in
        "api "*compare/abc...main)
            case "$scenario" in
                detached|off_main_tag) echo diverged ;;
                queued) echo ahead ;;
                *) echo identical ;;
            esac ;;
        "api "*matching-refs*) case "$scenario" in existing|missing|wrong_tag|prior) echo abc ;; esac ;;
        "api "*commits/refs/tags/*) if [[ "$scenario" == wrong_tag ]]; then echo def; else echo abc; fi ;;
        "api "*compare/*...abc) if [[ "$scenario" == behind ]]; then echo behind; else echo ahead; fi ;;
        "release view")
            if [[ "$3" == --json ]]; then
                if [[ "$scenario" == prior || "$scenario" == newer ]]; then echo v2.25.0
                elif [[ "$scenario" == existing || "$scenario" == missing || ( -f ../published && "$scenario" != stale_latest ) ]]; then echo v2.24.0
                else echo v2.23.0; fi
            elif [[ "$5" == assets ]]; then
                for asset in myRemote-*; do
                    [[ "$asset" == *.sha256 ]] && continue
                    if [[ "$scenario" == missing && "$asset" == *.dmg ]]; then continue; fi
                    hash=$(cut -d' ' -f1 "$asset.sha256")
                    if [[ "$scenario" == mismatch || "$scenario" == existing ]]; then hash=$(printf '%064d' 1); fi
                    printf '%s\tsha256:%s\n' "$asset" "$hash"
                done
            else
                case "$scenario" in
                    prerelease) echo '{"isDraft":false,"isPrerelease":true,"targetCommitish":"abc"}' ;;
                    draft) echo '{"isDraft":true,"isPrerelease":false,"targetCommitish":"abc"}' ;;
                    foreign) echo '{"isDraft":true,"isPrerelease":false,"targetCommitish":"def"}' ;;
                    existing|missing|prior) echo '{"isDraft":false,"isPrerelease":false,"targetCommitish":"abc"}' ;;
                    *) return 1 ;;
                esac
            fi ;;
        "release edit") [[ "$*" == *"--draft=false --latest" ]] && : > ../published ;;
        "release create"|"release upload") : > ../uploaded ;;
        *) return 99 ;;
    esac
}
source ../publish
STUB

for scenario in new existing draft queued missing prerelease foreign wrong_tag newer behind \
                mismatch detached off_main_tag stale_latest corrupt mislabeled prior; do
    mkdir -p "$root/$scenario/release"
    (
        cd "$root/$scenario/release"
        for asset in myRemote-{macOS-Universal.dmg,Linux-x86_64.AppImage,Linux-aarch64.AppImage,Windows-x64.zip}; do
            echo "$asset" > "$asset"
            sha256sum "$asset" > "$asset.sha256"
        done
        case "$scenario" in
            corrupt) echo changed > myRemote-Windows-x64.zip ;;
            mislabeled) cp myRemote-Linux-x86_64.AppImage.sha256 myRemote-Windows-x64.zip.sha256 ;;
        esac
    )
    (
        cd "$root/$scenario"
        actual=failed
        if env -i PATH="$root/bin" scenario="$scenario" /bin/bash ../stub >log 2>&1; then actual=ok; fi
        if test -f uploaded; then actual+=-upload; fi
        if test -f published; then actual+=-publish; fi
        case "$scenario" in
            new|draft|queued) expected=ok-upload-publish ;;
            existing) expected=ok ;;
            stale_latest) expected=failed-upload-publish ;;
            mismatch) expected=failed-upload ;;
            *) expected=failed ;;
        esac
        if [[ "$expected" != "$actual" ]]; then
            cat log >&2
            echo "$scenario expected $expected, got $actual" >&2
            exit 1
        fi
    )
done
echo "Release, retry, ancestry and integrity scenarios passed."
