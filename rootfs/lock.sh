# Sourced by rootfs/build.sh and the consumers' builds, after setting $cache.
#
# fetch_lock LOCK sets the array files to the files LOCK pins ("URL SHA256"
# lines), in its order: each is fetched from its URL into $cache if it is not
# there, and checked against its sha256.
#
# unpack_apk APK DIR unpacks an Alpine package's files into DIR, without running
# its scripts or keeping its metadata.

fetch_lock() {
	local url sha f
	files=()
	while read -r url sha; do
		# Comments and blank lines.
		case $url in "" | "#"*) continue ;; esac
		f=$cache/${url##*/}
		if [ ! -e "$f" ]; then
			curl -fsSL -o "$f.part" "$url"
			mv "$f.part" "$f"
		fi
		if ! echo "$sha  $f" | sha256sum -c --quiet --status; then
			echo "$(basename "$0"): $f does not have the sha256 $1 pins ($sha)" >&2
			exit 1
		fi
		files+=("$f")
	done <"$1"
}

unpack_apk() {
	tar -xpzf "$1" -C "$2" --warning=no-unknown-keyword \
		--exclude=.PKGINFO --exclude='.SIGN.*' --exclude='.pre-*' --exclude='.post-*' --exclude=.trigger
}
