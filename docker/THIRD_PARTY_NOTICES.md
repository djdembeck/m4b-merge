# Third-party media-tool notices

The image includes statically linked FFmpeg 9.1 and Fraunhofer FDK AAC 3.0.0 libraries used for audio probing and encoding.

## FFmpeg

FFmpeg is distributed under the GNU LGPL v2.1 or later. Optional components use their own licenses. The applicable license files are shipped in `/usr/local/share/bragibooks/licenses/` as `FFMPEG_LICENSE.md`, `FFMPEG_COPYING.LGPLv2.1`, `FFMPEG_COPYING.GPLv2`, and `FFMPEG_COPYING.GPLv3`.

FFmpeg source archive:

- Version: 9.1
- URL: https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz
- SHA-256: `1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433`

The build uses these configure arguments:

`--prefix=/usr/local --disable-doc --disable-debug --disable-x86asm --disable-autodetect --disable-shared --enable-static --enable-gpl --enable-version3 --enable-nonfree --enable-libfdk-xhe-aac --extra-ldflags="-static"`

FFmpeg marks builds configured with `--enable-nonfree` as unredistributable. These notices, the source locations, and the source-request method do not resolve that restriction and do not grant redistribution rights. Before distributing the image, retain the applicable redistribution permission from the rights holders.

## Fraunhofer FDK AAC

Fraunhofer FDK AAC 3.0.0 and its xHE-AAC encoder are distributed under separate Fraunhofer FDK licenses. Each license is shipped as its own file in `/usr/local/share/bragibooks/licenses/`:

- `FDK_AAC_NOTICE`: license for the Fraunhofer FDK AAC Codec Library.
- `FDK_XHE_AAC_NOTICE`: license for the Fraunhofer FDK Extended High Efficiency AAC Encoder, copied verbatim from `xhe-aac/NOTICE` in the FDK AAC 3.0.0 source archive.

Neither file contains the other notice.

FDK AAC source archive:

- Version: 3.0.0 (`v3.0.0` tag)
- URL: https://github.com/mstorsjo/fdk-aac/archive/refs/tags/v3.0.0.tar.gz
- SHA-256: `8538ea8f0f9915e460c106a13e1866a9e13c7ee48c1b67d0b2cf7b4e8159bd1a`

The licenses permit source and binary redistribution with conditions. Binary recipients must receive the complete license and free access to the corresponding source, including modifications. The licenses grant no express or implied patent license. Use requires authorization from the applicable patent owners or the licensing organization named in each notice (`Via Licensing` for FDK AAC and `Via Licensing Alliance` for xHE-AAC).

## Source access

The exact source archives are at the URLs above. The runtime image labels `com.bragibooks.ffmpeg.version`, `com.bragibooks.fdk-aac.version`, and `com.bragibooks.ffmpeg.configure` record the pinned versions and configure arguments. The labels `org.opencontainers.image.version` and `org.opencontainers.image.revision` identify the release.

To request the corresponding source, open an issue at https://github.com/djdembeck/m4b-merge/issues and include the image version or revision label. You can also inspect the build recipe in the project repository at https://github.com/djdembeck/m4b-merge.
