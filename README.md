# Tifon

A desktop viewer for TIFF and BigTIFF orthophotos. Tifon reads the visible region,
uses embedded GeoTIFF overviews when available and shows progress while sharper
detail loads. Zooming leaves the window frame in place.

## Build on macOS

Install Xcode to compile the macOS icon asset catalog.

```sh
make build
open target/Tifon.app
```

The command builds a release for the current Mac and signs the bundle ad hoc for local use.

## Run from Cargo

```sh
cargo run --locked --release -- /path/to/orthophoto.tif
```

Open a file from the toolbar or drop it on the canvas. Scroll or pinch to zoom,
drag to pan, and click **Fit** to return to the whole image.

Tifon displays the first image of a TIFF, including its internal pyramid when
present. It supports unsigned 8- and 16-bit grayscale and RGB images, and
4- and 8-bit palettes. Large orthophotos work best as tiled TIFFs with internal
overviews.
