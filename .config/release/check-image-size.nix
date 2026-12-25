# Fails the build of a container image that is over 30% bigger than its accepted
# size. One stray store path in a binary is enough to pack that path's whole
# closure into the image, such as the sources of all dependencies.
#
#   checkImageSize 276 image
#
# gives the image back. The number is MB (1000 * 1000 bytes) of the unpacked
# archive, so compression makes no difference. If an image grows for a good
# reason, or gets much smaller, change its number in the same commit.
{ runCommand }:
accepted: image:
runCommand image.name
  {
    inherit image;
    accepted = toString accepted;
    limit = builtins.floor (accepted * 1300000);
    passthru = { inherit (image) imageName imageTag; };
  }
  ''
    unpacked() { gzip -dcf "$image"; }

    bytes=$(unpacked | wc -c)
    size=$((bytes / 1000000))
    echo "$name: $size MB unpacked, accepted $accepted MB"

    if ((bytes > limit)); then
      mkdir layers
      unpacked | tar -x -C layers
      echo "error: the image $name is $size MB unpacked, over 30% more than the accepted $accepted MB."
      echo "Its biggest parts, in MB:"
      find layers -name '*.tar' -type f -exec tar -Ptvf {} \; \
        | awk '{
            n = split($6, p, "/")
            i = p[1] == "." || p[1] == "" ? 2 : 1
            part = p[i] == "nix" && n > i + 2 ? p[i + 2] : p[i]
            count[part]++; size[part] += $3
          }
          END { for (part in size) printf "%8.1f  %s\n", size[part] / 1000000, part }' \
        | sort -rn >parts
      head -n 15 parts
      echo "($(wc -l <parts) parts in all)"
      echo "If they belong in the image, raise its accepted size where the image is defined."
      exit 1
    fi

    ln -s "$image" "$out"
  ''
