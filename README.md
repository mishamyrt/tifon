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

On Windows, the toolbar at the top of the window contains **Open…**, **Export…**,
**Select Area…**, and **Deselect Area**. On other platforms, these commands are
in the **File** and **Edit** menus. Press **⌘O** on macOS or **Ctrl+O** on other
platforms to open a file. You can also drop a file on the
canvas. Scroll or pinch to zoom, drag to pan, and click **Fit** in the status bar
to return to the whole image.

Choose **Export…** to set the width or height in pixels. Tifon
calculates the other dimension from the original proportions. To export part
of a raster, choose **Select Area…**, click the polygon corners and
press **Enter** before exporting. Use **Deselect Area** to return to
whole-image export. TIFF exports retain the GeoTIFF georeference and use
transparency for pixels outside the polygon or marked NoData.

Tifon displays the first image of a TIFF, including its internal pyramid when
present. It supports unsigned 8- and 16-bit grayscale and RGB images, and
4- and 8-bit palettes. Large orthophotos work best as tiled TIFFs with internal
overviews.
