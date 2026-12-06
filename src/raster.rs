//! Map-facing TIFF reader. The library parses directories and decodes each
//! tile/strip band. We choose the image level and sample the viewport.

use anyhow::{bail, ensure, Context, Result};
use eframe::egui::{Color32, ColorImage};
use fast_tiff_lib::ifd::{read_header, read_ifd, RawIfdEntry, TiffFlavor};
use fast_tiff_lib::index::{Bytes, Region};
use fast_tiff_lib::{
    decode::read_frame_bytes_into, ByteOrder, Compression, FrameInfo, SampleFormat, TiffStack,
};
use std::collections::HashSet;
use std::fs::File;
use std::ops::Range;
use std::path::Path;

mod export;
pub use export::Mask;

pub struct Raster {
    data: Bytes,
    order: ByteOrder,
    pub levels: Vec<Level>,
}

pub struct Level {
    frame: FrameInfo,
    palette: Vec<[u8; 3]>,
    alpha: u32,
}

impl Level {
    pub fn size(&self) -> [u32; 2] {
        [self.frame.width, self.frame.height]
    }

    fn new(frame: FrameInfo, tags: &Tags<'_>) -> Result<Self> {
        let spp = frame.samples_per_pixel;
        let gray = matches!(frame.photometric, 0 | 1) && matches!(spp, 1 | 2);
        let rgb = frame.photometric == 2 && matches!(spp, 3 | 4);
        let indexed = frame.photometric == 3 && spp == 1;
        ensure!(
            frame.width > 0
                && frame.height > 0
                && frame.sample_format == SampleFormat::UnsignedInt
                && ((matches!(frame.bits_per_sample, 8 | 16) && (gray || rgb))
                    || (matches!(frame.bits_per_sample, 4 | 8) && indexed)),
            "Unsupported TIFF pixels. Expected unsigned grayscale, RGB or a palette."
        );
        let palette = if indexed {
            let count = 1 << frame.bits_per_sample;
            let colors = tags.array(320, count * 3)?;
            ensure!(colors.len() == count * 3, "Incomplete TIFF color map");
            (0..count)
                .map(|i| std::array::from_fn(|c| (colors[c * count + i] >> 8) as u8))
                .collect()
        } else {
            Vec::new()
        };
        let alpha = if (gray && spp == 2) || (rgb && spp == 4) {
            tags.get(338, 0)?
        } else {
            0
        };
        Ok(Self {
            frame,
            palette,
            alpha,
        })
    }
}

/// A rectangle in one level, sampled uniformly before upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub level: usize,
    pub x: Range<u32>,
    pub y: Range<u32>,
    pub step: u32,
}

impl Patch {
    pub fn covers(&self, other: &Self) -> bool {
        self.level == other.level
            && self.step <= other.step
            && self.x.start <= other.x.start
            && self.x.end >= other.x.end
            && self.y.start <= other.y.start
            && self.y.end >= other.y.end
    }
}

impl Raster {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        // As with TiffStack::open, the file must stay unchanged while mapped.
        let data = Bytes::Mapped(unsafe { memmap2::Mmap::map(&file)? });
        Self::index(data)
    }

    pub fn file_size(&self) -> usize {
        self.data.len()
    }

    fn index(data: Bytes) -> Result<Self> {
        let (order, flavor, first) = read_header(&data)?;
        let base = read_ifd(&data, usize::try_from(first)?, order, flavor)?;
        let tags = Tags(&base.entries, &data, order);
        let sub_ifds = tags.array(330, 32)?;
        let next_is_reduced = if base.next_offset == 0 {
            false
        } else {
            let next = read_ifd(&data, usize::try_from(base.next_offset)?, order, flavor)?;
            Tags(&next.entries, &data, order).get(254, 0)? & 5 == 1
        };
        let levels = if sub_ifds.is_empty() && !next_is_reduced {
            let stack = TiffStack::from_bytes(data)?;
            let frame = stack
                .frames
                .into_iter()
                .next()
                .context("TIFF has no images")?;
            let level = Level::new(frame, &Tags(&base.entries, &stack.data, order))?;
            return Ok(Self {
                data: stack.data,
                order,
                levels: vec![level],
            });
        } else {
            pyramid(
                &data,
                order,
                flavor,
                first,
                tags,
                sub_ifds,
                base.next_offset,
            )?
        };
        Ok(Self {
            data,
            order,
            levels,
        })
    }

    pub fn render(
        &self,
        patch: &Patch,
        mut progress: impl FnMut(u8) -> bool,
    ) -> Result<Option<ColorImage>> {
        let level = &self.levels[patch.level];
        let frame = &level.frame;
        let [width, height] = [
            (patch.x.end - patch.x.start).div_ceil(patch.step) as usize,
            (patch.y.end - patch.y.start).div_ceil(patch.step) as usize,
        ];
        let band_height = frame
            .tile_size
            .map_or(frame.rows_per_strip, |(_, h)| h)
            .max(1);
        let mut pixels = Vec::with_capacity(width * height);
        let mut bytes = Vec::new();
        let mut output_y = 0;
        while output_y < height {
            if !progress((output_y * 100 / height) as u8) {
                return Ok(None);
            }
            let y = patch.y.start + output_y as u32 * patch.step;
            let band = self.read_band(level, patch.x.clone(), y, &mut bytes)?;
            let shift = if frame.bits_per_sample == 16 { 8 } else { 0 };
            let band_end = y
                .saturating_sub(y % band_height)
                .saturating_add(band_height);
            let next_y = band.region.rows.end.min(band_end).min(patch.y.end);
            let next_output = (next_y - patch.y.start).div_ceil(patch.step) as usize;
            for row in output_y..next_output {
                let y = patch.y.start + row as u32 * patch.step;
                for col in 0..width {
                    let x = patch.x.start + col as u32 * patch.step;
                    let sample = |channel| (band.sample(&bytes, x, y, channel) >> shift) as u8;
                    let [r, g, b] = match frame.photometric {
                        2 => [sample(0), sample(1), sample(2)],
                        3 => level
                            .palette
                            .get(usize::from(sample(0)))
                            .copied()
                            .context("TIFF palette index is out of range")?,
                        gray => {
                            let value = sample(0);
                            [if gray == 0 { 255 - value } else { value }; 3]
                        }
                    };
                    let color = match level.alpha {
                        1 => Color32::from_rgba_premultiplied(r, g, b, sample(band.spp - 1)),
                        2 => Color32::from_rgba_unmultiplied(r, g, b, sample(band.spp - 1)),
                        _ => Color32::from_rgb(r, g, b),
                    };
                    pixels.push(color);
                }
            }
            output_y = next_output;
        }
        Ok(Some(ColorImage::new([width, height], pixels)))
    }

    fn read_band(&self, level: &Level, x: Range<u32>, y: u32, bytes: &mut Vec<u8>) -> Result<Band> {
        let region = level.frame.crop(x, y..y + 1)?;
        let frame = &region.frame;
        let area = frame.pixel_count()?;
        let spp = usize::from(frame.samples_per_pixel);
        let wide = frame.bits_per_sample == 16;
        let sample_bytes = if wide { 2 } else { 1 };
        let expected = area
            .checked_mul(spp * sample_bytes)
            .context("TIFF band size overflow")?;
        let padded = frame.tile_size.map_or(expected as u64, |(tw, th)| {
            u64::from(frame.width.div_ceil(tw))
                .saturating_mul(tw.into())
                .saturating_mul(th.into())
                .saturating_mul((spp * sample_bytes) as u64)
        });
        ensure!(
            padded <= 128 * 1024 * 1024,
            "A TIFF strip or tile row is too large to decode. Use smaller tiles or strips."
        );
        read_frame_bytes_into(&self.data, frame, self.order, ByteOrder::host(), bytes)?;
        ensure!(
            bytes.len() == expected && region.rows.contains(&y),
            "Incomplete TIFF band"
        );
        Ok(Band {
            planar: frame.is_planar(),
            region,
            area,
            spp,
            wide,
        })
    }
}

struct Band {
    region: Region,
    area: usize,
    spp: usize,
    planar: bool,
    wide: bool,
}

impl Band {
    fn sample(&self, bytes: &[u8], x: u32, y: u32, channel: usize) -> u16 {
        let pixel = (y - self.region.rows.start) as usize * self.region.frame.width as usize
            + (x - self.region.cols.start) as usize;
        let i = if self.planar {
            channel * self.area + pixel
        } else {
            pixel * self.spp + channel
        };
        if self.wide {
            u16::from_ne_bytes([bytes[i * 2], bytes[i * 2 + 1]])
        } else {
            u16::from(bytes[i])
        }
    }
}

struct Tags<'a>(&'a [RawIfdEntry], &'a [u8], ByteOrder);

impl Tags<'_> {
    fn get(&self, tag: u16, default: u32) -> Result<u32> {
        let Some(entry) = self.0.iter().find(|e| e.tag == tag) else {
            return Ok(default);
        };
        ensure!(entry.count == 1, "Expected a scalar TIFF tag {tag}");
        Ok(entry.as_u32(self.1, self.2)?)
    }

    fn array(&self, tag: u16, limit: usize) -> Result<Vec<u64>> {
        let Some(entry) = self.0.iter().find(|e| e.tag == tag) else {
            return Ok(Vec::new());
        };
        ensure!(
            entry.count <= limit as u64,
            "Too many values in TIFF tag {tag}"
        );
        Ok(entry.as_u64_array(self.1, self.2)?)
    }

    /// The published stack reader expects uniform pages. For a pyramid, pass
    /// the descriptors for individual tiled images to its normal decoders.
    fn tiled_level(&self) -> Result<Level> {
        let width = self.get(256, 0)?;
        let height = self.get(257, 0)?;
        let tw = self.get(322, 0)?;
        let th = self.get(323, 0)?;
        let planar_config = u16::try_from(self.get(284, 1)?)?;
        let samples_per_pixel = u16::try_from(self.get(277, 1)?)?;
        ensure!(
            width > 0 && height > 0 && tw > 0 && th > 0,
            "Expected tiled TIFF pyramid levels"
        );
        ensure!(
            matches!(planar_config, 1 | 2) && (1..=4).contains(&samples_per_pixel),
            "Unsupported TIFF sample layout"
        );
        let pieces = u64::from(width.div_ceil(tw)) * u64::from(height.div_ceil(th));
        let planes = if planar_config == 2 {
            u64::from(samples_per_pixel)
        } else {
            1
        };
        let count = usize::try_from(
            pieces
                .checked_mul(planes)
                .context("TIFF tile grid is too large")?,
        )?;
        ensure!(
            count <= self.1.len() && count <= 4_000_000,
            "TIFF tile table is too large"
        );
        let offsets = self.array(324, count)?;
        let lengths = self.array(325, count)?;
        ensure!(
            offsets.len() == count && lengths.len() == count,
            "Incomplete TIFF tile table"
        );
        let compression = match self.get(259, 1)? {
            1 => Compression::None,
            5 => Compression::Lzw,
            8 | 32946 => Compression::Deflate,
            32773 => Compression::PackBits,
            34926 | 50000 => Compression::Zstd,
            value => bail!("Unsupported TIFF compression {value}"),
        };
        let bits = self.array(258, usize::from(samples_per_pixel))?;
        let depth = bits.first().copied().unwrap_or(1);
        ensure!(bits.iter().all(|&b| b == depth), "Mixed TIFF sample depths");
        let formats = self.array(339, usize::from(samples_per_pixel))?;
        ensure!(
            formats.iter().all(|&f| f == 1),
            "Unsupported TIFF sample format"
        );
        let predictor = u16::try_from(self.get(317, 1)?)?;
        ensure!(
            matches!(predictor, 1 | 2),
            "Unsupported TIFF predictor {predictor}"
        );
        Level::new(
            FrameInfo {
                width,
                height,
                samples_per_pixel,
                compression,
                predictor,
                planar_config,
                bits_per_sample: u16::try_from(depth)?,
                sample_format: SampleFormat::UnsignedInt,
                photometric: u16::try_from(self.get(262, 1)?)?,
                tile_size: Some((tw, th)),
                ink_set: 1,
                strip_offsets: offsets.into(),
                strip_byte_counts: lengths.into(),
                rows_per_strip: th,
            },
            self,
        )
    }
}

fn pyramid(
    data: &[u8],
    order: ByteOrder,
    flavor: TiffFlavor,
    first: u64,
    base: Tags<'_>,
    sub_ifds: Vec<u64>,
    mut next: u64,
) -> Result<Vec<Level>> {
    let base = base.tiled_level()?;
    let [base_w, base_h] = base.size();
    let mut levels = vec![base];
    let mut seen = HashSet::from([first]);
    let mut offsets = sub_ifds.into_iter();
    loop {
        let (offset, sub_ifd) = match offsets.next() {
            Some(offset) => (offset, true),
            None if next != 0 => (next, false),
            None => break,
        };
        if !seen.insert(offset) {
            ensure!(!sub_ifd, "Cyclic TIFF SubIFD list");
            break;
        }
        ensure!(seen.len() <= 33, "Too many TIFF pyramid levels");
        let ifd = read_ifd(data, usize::try_from(offset)?, order, flavor)?;
        let tags = Tags(&ifd.entries, data, order);
        let flags = tags.get(254, 0)?;
        if !sub_ifd {
            if flags & 5 != 1 {
                break;
            }
            next = ifd.next_offset;
        }
        if flags & 4 != 0 {
            continue;
        }
        let w = tags.get(256, 0)?;
        let h = tags.get(257, 0)?;
        if w <= base_w && h <= base_h && (w < base_w || h < base_h) {
            levels.push(tags.tiled_level()?);
        }
    }
    ensure!(levels.len() > 1, "TIFF has no usable overview levels");
    levels.sort_by_key(|l| std::cmp::Reverse(u64::from(l.frame.width) * u64::from(l.frame.height)));
    Ok(levels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fast_tiff_lib::{SampleType, TiffWriter, WriterOptions};

    #[test]
    fn reads_and_crops_a_regular_tiff() {
        let options = WriterOptions::new(4, 4, SampleType::U16).rows_per_strip(2);
        let mut writer = TiffWriter::new(std::io::Cursor::new(Vec::new()), options).unwrap();
        writer
            .write_frame_u16(&(0..16).map(|p| p * 256).collect::<Vec<_>>())
            .unwrap();
        let data = writer.finish().unwrap().into_inner();
        let file_size = data.len();
        let raster = Raster::index(data.into()).unwrap();
        assert_eq!(raster.file_size(), file_size);
        let patch = Patch {
            level: 0,
            x: 1..4,
            y: 1..4,
            step: 2,
        };
        let image = raster.render(&patch, |_| true).unwrap().unwrap();
        assert_eq!(image.size, [2, 2]);
        assert_eq!(image.pixels, [5, 7, 13, 15].map(Color32::from_gray));
    }

    fn tiled_pyramid(as_sub_ifd: bool) -> Vec<u8> {
        fn directory(file: &mut Vec<u8>, tags: &[(u16, u32)], next: u32) {
            file.extend((tags.len() as u16).to_le_bytes());
            for &(tag, value) in tags {
                file.extend(tag.to_le_bytes());
                file.extend(4u16.to_le_bytes());
                file.extend(1u32.to_le_bytes());
                file.extend(value.to_le_bytes());
            }
            file.extend(next.to_le_bytes());
        }
        let base_pixels = 8;
        let overview_pixels = base_pixels + 16 * 16;
        let base_directory = overview_pixels + 16 * 16;
        let mut file = b"II*\0".to_vec();
        file.extend((base_directory as u32).to_le_bytes());
        file.resize(base_directory, 90);
        file[overview_pixels..].fill(40);
        let mut tags = vec![
            (254, 0),
            (256, 16),
            (257, 16),
            (258, 8),
            (262, 1),
            (322, 16),
            (323, 16),
            (324, base_pixels as u32),
            (325, 256),
        ];
        let next = (base_directory + 6 + 12 * (tags.len() + usize::from(as_sub_ifd))) as u32;
        if as_sub_ifd {
            tags.push((330, next));
        }
        directory(&mut file, &tags, if as_sub_ifd { 0 } else { next });
        assert_eq!(file.len(), next as usize);
        tags.truncate(9);
        tags[0].1 = 1;
        tags[1].1 = 8;
        tags[2].1 = 8;
        tags[7].1 = overview_pixels as u32;
        directory(&mut file, &tags, 0);
        file
    }

    #[test]
    fn a_reduced_image_is_an_overview_and_base_pixels_are_still_accessible() {
        for sub_ifd in [false, true] {
            let raster = Raster::index(tiled_pyramid(sub_ifd).into()).unwrap();
            assert_eq!(
                raster.levels.iter().map(Level::size).collect::<Vec<_>>(),
                [[16, 16], [8, 8]]
            );
            for (level, shade) in [(0, 90), (1, 40)] {
                let patch = Patch {
                    level,
                    x: 4..8,
                    y: 5..7,
                    step: 1,
                };
                let image = raster.render(&patch, |_| true).unwrap().unwrap();
                assert_eq!(image.size, [4, 2]);
                assert_eq!(image.pixels, [Color32::from_gray(shade); 8]);
                assert!(raster.render(&patch, |_| false).unwrap().is_none());
            }
        }
    }

    #[test]
    fn keyboard_zoom_changes_only_the_map_scale() {
        use eframe::{egui, App};
        use std::cmp::Ordering::{Greater, Less};
        let raster = Raster::index(tiled_pyramid(false).into()).unwrap();
        let ctx = egui::Context::default();
        let mut app = crate::Viewer::new(&ctx);
        app.document = Some(crate::Document::new(raster));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let frame = |app: &mut crate::Viewer, events| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()))
        };
        frame(&mut app, Vec::new());
        let ui_zoom = ctx.zoom_factor();
        for (key, direction) in [
            (egui::Key::Plus, Greater),
            (egui::Key::Equals, Greater),
            (egui::Key::Minus, Less),
        ] {
            let before = app.document.as_ref().unwrap().zoom;
            let output = frame(
                &mut app,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
            );
            let after = app.document.as_ref().unwrap().zoom;
            assert_eq!(after.partial_cmp(&before), Some(direction), "{key:?}");
            assert!(output.viewport_output.values().all(|viewport| {
                viewport.commands.iter().all(|command| {
                    !matches!(
                        command,
                        egui::ViewportCommand::InnerSize(_)
                            | egui::ViewportCommand::OuterPosition(_)
                    )
                })
            }));
            // egui applies a pending UI zoom change at the start of the next frame.
            frame(&mut app, Vec::new());
            assert_eq!(ctx.zoom_factor(), ui_zoom, "{key:?}");
        }
    }

    #[test]
    fn canvas_clicks_close_a_selection_in_source_coordinates() {
        use eframe::{egui, App};
        let raster = Raster::index(tiled_pyramid(false).into()).unwrap();
        let ctx = egui::Context::default();
        let mut app = crate::Viewer::new(&ctx);
        let mut doc = crate::Document::new(raster);
        doc.fit = false;
        doc.zoom = 10.0;
        app.document = Some(doc);
        app.menu_action(crate::MenuAction::Select, &ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let frame = |app: &mut crate::Viewer, events| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()))
        };
        frame(&mut app, Vec::new());
        for pos in [
            egui::pos2(395.0, 277.0),
            egui::pos2(405.0, 277.0),
            egui::pos2(405.0, 282.0),
        ] {
            frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                frame(
                    &mut app,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        }
        frame(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let doc = app.document.as_ref().unwrap();
        assert_eq!(doc.selection.len(), 3);
        assert!(doc.mask.is_some());
        assert!(!doc.selecting);
        assert!((doc.selection[1][0] - doc.selection[0][0] - 1.0).abs() < 1e-10);
        let selected_size = doc.raster.export_size(doc.mask.as_ref());
        app.menu_action(crate::MenuAction::Export, &ctx);
        assert_eq!(app.export_size.take().unwrap().pixels, selected_size);

        app.menu_action(crate::MenuAction::Deselect, &ctx);
        app.menu_action(crate::MenuAction::Export, &ctx);
        assert_eq!(app.export_size.take().unwrap().pixels, [16, 16]);
    }

    #[test]
    #[ignore = "set TIFON_TEST_MAP to a tiled pyramidal GeoTIFF"]
    fn reads_an_actual_orthophoto() {
        let path = std::env::var_os("TIFON_TEST_MAP").expect("set TIFON_TEST_MAP");
        let raster = Raster::open(Path::new(&path)).unwrap();
        let overview = raster.levels.len() - 1;
        assert!(overview > 0);
        let [w, h] = raster.levels[overview].size();
        let overview = Patch {
            level: overview,
            x: 0..w,
            y: 0..h,
            step: w.max(h).div_ceil(1024),
        };
        let image = raster.render(&overview, |_| true).unwrap().unwrap();
        assert!(image
            .pixels
            .iter()
            .any(|pixel| pixel.a() != 0 && pixel.r() > 0));
        let [w, h] = raster.levels[0].size();
        let patch = Patch {
            level: 0,
            x: w / 2..w / 2 + 512,
            y: h / 2..h / 2 + 512,
            step: 1,
        };
        let image = raster.render(&patch, |_| true).unwrap().unwrap();
        assert_eq!(image.size, [512, 512]);
    }
}
