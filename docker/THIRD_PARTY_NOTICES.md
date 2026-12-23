# Third-party media-tool notices

The image includes statically linked FFmpeg 9.1 and Fraunhofer FDK AAC/xHE-AAC libraries used for audio probing and encoding.

## FFmpeg

FFmpeg is distributed under the GNU LGPL v2.1 or later. Optional components use their own licenses. See `COPYING.LGPLv2.1`, `COPYING.GPLv2`, `COPYING.GPLv3`, and `LICENSE.md` in the FFmpeg source distribution.

The build uses `--enable-gpl --enable-version3 --enable-nonfree --enable-libfdk-xhe-aac`. FFmpeg marks nonfree builds as unredistributable. Before public publication, retain the applicable redistribution permission and source-offer documentation.

## Fraunhofer FDK AAC

Fraunhofer FDK AAC and xHE-AAC are distributed under the Fraunhofer FDK license. The complete notice is included in this directory as `FDK_AAC_NOTICE`.

The license permits source and binary redistribution with conditions. Binary recipients must receive the complete license and free access to the corresponding source, including modifications. The license grants no express or implied patent license; use requires authorization from the applicable patent owners or Via Licensing.

## Source access

The exact FFmpeg and FDK source revisions, configure flags, and build instructions are recorded with the image release. Recipients can request the corresponding source from the release maintainer using the source locations and release identity in `README.md`.
