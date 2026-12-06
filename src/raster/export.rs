use super::{read_header, read_ifd, Band, Raster, Tags};
use anyhow::{ensure, Context, Result};
use std::io::{BufWriter, Seek, Write};
use std::ops::Range;
use std::path::Path;
use tiff::encoder::{
    colortype::{ColorType, RGBA16, RGBA8},
    DirectoryEncoder, TiffEncoder, TiffKind, TiffKindBig, TiffKindStandard, TiffValue,
};
use tiff::tags::Tag;

#[derive(Clone)]
pub struct Mask(Vec<[f64; 2]>);

impl Mask {
    pub fn new(points: &[[f64; 2]]) -> Option<Self> {
        let first = *points.first()?;
        let second = *points.iter().find(|&&point| point != first)?;
        points
            .iter()
            .any(|&[x, y]| {
                (second[0] - first[0]) * (y - first[1]) != (second[1] - first[1]) * (x - first[0])
            })
            .then(|| Self(points.to_vec()))
    }

    fn bounds(&self, axis: usize, limit: u32) -> Range<u32> {
        let (min, max) = self
            .0
            .iter()
            .fold((f64::INFINITY, 0.0f64), |(min, max), p| {
                (min.min(p[axis]), max.max(p[axis]))
            });
        (min.floor() as u32).min(limit)..(max.ceil() as u32).min(limit)
    }

    fn crossings(&self, y: f64, crossings: &mut Vec<f64>) {
        crossings.clear();
        let edges = self.0.iter().zip(self.0.iter().cycle().skip(1));
        for (&[x0, y0], &[x1, y1]) in edges {
            if (y0 > y) != (y1 > y) {
                crossings.push(x0 + (y - y0) / (y1 - y0) * (x1 - x0));
            }
        }
        crossings.sort_unstable_by(f64::total_cmp);
    }
}

struct Export<'a> {
    raster: &'a Raster,
    mask: Option<&'a Mask>,
    origin: [u32; 2],
    scale: [f64; 2],
    size: [u32; 2],
    nodata: Option<u16>,
}

impl Raster {
    fn export_bounds(&self, mask: Option<&Mask>) -> [Range<u32>; 2] {
        let [w, h] = self.levels[0].size();
        mask.map_or([0..w, 0..h], |mask| [mask.bounds(0, w), mask.bounds(1, h)])
    }

    pub fn export_size(&self, mask: Option<&Mask>) -> [u32; 2] {
        self.export_bounds(mask)
            .map(|range| range.end - range.start)
    }

    pub fn export(
        &self,
        mask: Option<&Mask>,
        size: [u32; 2],
        path: &Path,
        progress: impl FnMut(u8),
    ) -> Result<()> {
        ensure!(!size.contains(&0), "Invalid export dimensions");
        match path.symlink_metadata() {
            Ok(_) => anyhow::bail!("The file already exists. Choose a new TIFF filename."),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let [x, y] = self.export_bounds(mask);
        ensure!(
            !x.is_empty() && !y.is_empty(),
            "The selection misses the image"
        );
        let span = [x.end - x.start, y.end - y.start];
        let scale = std::array::from_fn(|i| f64::from(span[i]) / f64::from(size[i]));

        let (order, flavor, first) = read_header(&self.data)?;
        let base = read_ifd(&self.data, usize::try_from(first)?, order, flavor)?;
        let tags = Tags(&base.entries, &self.data, order);
        let nodata = tags.ascii(Tag::GdalNodata)?.and_then(|value| {
            let value = value.trim().parse::<f64>().ok()?;
            (value.fract() == 0.0 && (0.0..=f64::from(u16::MAX)).contains(&value))
                .then_some(value as u16)
        });
        let export = Export {
            raster: self,
            mask,
            origin: [x.start, y.start],
            scale,
            size,
            nodata,
        };
        export.save(path, &tags, progress)
    }
}

impl Export<'_> {
    fn save(&self, path: &Path, tags: &Tags<'_>, mut progress: impl FnMut(u8)) -> Result<()> {
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        {
            let [width, height] = self.size;
            let mut writer = BufWriter::new(temp.as_file_mut());
            let pixels = u64::from(width) * u64::from(height);
            let wide = self.raster.levels[0].frame.bits_per_sample == 16;
            // Leave room for strip offsets and metadata in classic TIFF.
            let big = pixels > (3 << 30) / if wide { 8 } else { 4 };
            match (wide, big) {
                (false, false) => self.write::<RGBA8, TiffKindStandard>(
                    &mut writer,
                    tags,
                    |v| v as u8,
                    &mut progress,
                )?,
                (true, false) => {
                    self.write::<RGBA16, TiffKindStandard>(&mut writer, tags, |v| v, &mut progress)?
                }
                (false, true) => {
                    self.write::<RGBA8, TiffKindBig>(&mut writer, tags, |v| v as u8, &mut progress)?
                }
                (true, true) => {
                    self.write::<RGBA16, TiffKindBig>(&mut writer, tags, |v| v, &mut progress)?
                }
            }
            writer.flush()?;
        }
        temp.persist_noclobber(path)
            .context("Could not save the export. Choose a new TIFF filename.")?;
        Ok(())
    }

    fn write<C: ColorType, K: TiffKind>(
        &self,
        writer: impl Write + Seek,
        tags: &Tags<'_>,
        sample: impl Fn(u16) -> C::Inner + Copy,
        progress: &mut impl FnMut(u8),
    ) -> Result<()>
    where
        [C::Inner]: TiffValue,
    {
        // shortcut: the encoder's streaming strip API writes raw samples; add compression when export size warrants it.
        let mut encoder = TiffEncoder::<_, K>::new_generic(writer)?;
        let [width, height] = self.size;
        let mut image = encoder.new_image::<C>(width, height)?;
        // RGBA already has four samples, so label the fourth without adding a fifth.
        image.encoder().write_tag(Tag::ExtraSamples, 2u16)?;
        tags.write_georeference(image.encoder(), self.origin.map(f64::from), self.scale)?;

        let mut strip = Vec::new();
        let mut has_data = false;
        self.scan(|y, row| {
            progress((u64::from(y) * 100 / u64::from(height)) as u8);
            has_data |= row.iter().any(|pixel| pixel[3] != 0);
            strip.extend(row.iter().flatten().copied().map(sample));
            if strip.len() as u64 == image.next_strip_sample_count() {
                image.write_strip(&strip)?;
                strip.clear();
            }
            Ok(())
        })?;
        ensure!(
            self.mask.is_none() || has_data,
            "The selection has no data at this resolution"
        );
        image.finish()?;
        Ok(())
    }

    fn edge(&self, axis: usize, index: u32) -> f64 {
        f64::from(self.origin[axis]) + f64::from(index) * self.scale[axis]
    }

    fn scan(&self, mut row_ready: impl FnMut(u32, &[[u16; 4]]) -> Result<()>) -> Result<()> {
        let level = &self.raster.levels[0];
        let max = if level.frame.bits_per_sample == 16 {
            u16::MAX
        } else {
            255
        };
        let [width, height] = self.size;
        let source_size = level.size();
        let source_x = self.origin[0]..(self.edge(0, width).round() as u32).min(source_size[0]);
        ensure!(
            width <= 16 * 1024 * 1024,
            "An export row is too wide. Reduce the resolution."
        );
        let mut row = vec![[0u16; 4]; width as usize];
        let mut crossings = Vec::new();
        let mut band: Option<Band> = None;
        let mut bytes = Vec::new();

        for out_y in 0..height {
            let center_y = self.edge(1, out_y) + self.scale[1] * 0.5;
            let src_y = (center_y as u32).min(source_size[1] - 1);
            if let Some(mask) = self.mask {
                mask.crossings(center_y, &mut crossings);
            } else {
                crossings.clear();
                crossings.extend([self.edge(0, 0), self.edge(0, width)]);
            }
            row.fill([0; 4]);
            for span in crossings.as_chunks::<2>().0 {
                let column = |edge: f64| {
                    (((edge - f64::from(self.origin[0])) / self.scale[0] - 0.5).ceil() as u32)
                        .min(width)
                };
                let (start, end) = (column(span[0]), column(span[1]));
                if start >= end {
                    continue;
                }
                if band
                    .as_ref()
                    .is_none_or(|b| !b.region.rows.contains(&src_y))
                {
                    band =
                        Some(
                            self.raster
                                .read_band(level, source_x.clone(), src_y, &mut bytes)?,
                        );
                }
                let band = band.as_ref().expect("loaded band");
                for col in start..end {
                    let src_x =
                        ((self.edge(0, col) + self.scale[0] * 0.5) as u32).min(source_size[0] - 1);
                    let sample = |channel| band.sample(&bytes, src_x, src_y, channel);
                    let value = sample(0);
                    let photometric = level.frame.photometric;
                    let rgb = (photometric == 2).then(|| [value, sample(1), sample(2)]);
                    if self
                        .nodata
                        .is_some_and(|n| rgb.unwrap_or([value; 3]) == [n; 3])
                    {
                        continue;
                    }
                    let alpha = match level.alpha {
                        1 | 2 => sample(band.spp - 1),
                        _ => max,
                    };
                    if alpha == 0 {
                        continue;
                    }
                    let colors = match photometric {
                        2 => rgb.expect("RGB samples"),
                        3 => level
                            .palette
                            .get(usize::from(value))
                            .context("TIFF palette index is out of range")?
                            .map(u16::from),
                        0 => [max - value; 3],
                        _ => [value; 3],
                    };
                    let [r, g, b] = if level.alpha == 1 {
                        colors.map(|c| {
                            let a = u32::from(alpha);
                            let full = u32::from(max);
                            ((u32::from(c) * full + a / 2) / a).min(full) as u16
                        })
                    } else {
                        colors
                    };
                    row[col as usize] = [r, g, b, alpha];
                }
            }
            row_ready(out_y, &row)?;
        }
        Ok(())
    }
}

impl Tags<'_> {
    fn ascii(&self, tag: Tag) -> Result<Option<String>> {
        self.0
            .iter()
            .find(|e| e.tag == tag.to_u16())
            .map(|e| {
                ensure!(
                    e.field_type == 2 && e.count <= 65_536,
                    "Invalid TIFF text tag {tag:?}"
                );
                Ok(e.as_ascii(self.1, self.2)?)
            })
            .transpose()
    }

    fn doubles(&self, tag: Tag, limit: u64) -> Result<Vec<f64>> {
        let Some(entry) = self.0.iter().find(|e| e.tag == tag.to_u16()) else {
            return Ok(Vec::new());
        };
        ensure!(
            entry.field_type == 12 && entry.count <= limit,
            "Invalid GeoTIFF tag {tag:?}"
        );
        Ok(entry
            .owned_bytes(self.1, self.2)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| self.2.f64_from(bytes))
            .collect())
    }

    fn write_georeference<W: Write + Seek, K: TiffKind>(
        &self,
        encoder: &mut DirectoryEncoder<'_, W, K>,
        mut origin: [f64; 2],
        scale: [f64; 2],
    ) -> Result<()> {
        let keys = self
            .array(Tag::GeoKeyDirectoryTag.to_u16(), 65_536)?
            .into_iter()
            .map(u16::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !keys.is_empty() {
            ensure!(keys.len() >= 4, "Invalid GeoTIFF key directory");
            if keys
                .as_chunks::<4>()
                .0
                .iter()
                .skip(1)
                .take(usize::from(keys[3]))
                .any(|key| *key == [1025, 0, 1, 2])
            {
                // PixelIsPoint tags use pixel centers; the selection uses pixel edges.
                for i in 0..2 {
                    origin[i] += (scale[i] - 1.0) * 0.5;
                }
            }
            encoder.write_tag(Tag::GeoKeyDirectoryTag, keys.as_slice())?;
        }
        let params = self.doubles(Tag::GeoDoubleParamsTag, 65_536)?;
        if !params.is_empty() {
            encoder.write_tag(Tag::GeoDoubleParamsTag, params.as_slice())?;
        }
        if let Some(ascii) = self.ascii(Tag::GeoAsciiParamsTag)? {
            encoder.write_tag(Tag::GeoAsciiParamsTag, ascii.as_str())?;
        }

        let mut matrix = self.doubles(Tag::ModelTransformationTag, 16)?;
        if !matrix.is_empty() {
            ensure!(matrix.len() == 16, "Invalid GeoTIFF transformation");
            for row in matrix.as_chunks_mut::<4>().0 {
                row[3] += row[0] * origin[0] + row[1] * origin[1];
                row[0] *= scale[0];
                row[1] *= scale[1];
            }
            encoder.write_tag(Tag::ModelTransformationTag, matrix.as_slice())?;
        }
        let mut pixel_scale = self.doubles(Tag::ModelPixelScaleTag, 3)?;
        if !pixel_scale.is_empty() {
            ensure!(pixel_scale.len() == 3, "Invalid GeoTIFF pixel scale");
            pixel_scale[0] *= scale[0];
            pixel_scale[1] *= scale[1];
            encoder.write_tag(Tag::ModelPixelScaleTag, pixel_scale.as_slice())?;
        }
        let mut tiepoints = self.doubles(Tag::ModelTiepointTag, 65_536)?;
        if !tiepoints.is_empty() {
            ensure!(tiepoints.len() % 6 == 0, "Invalid GeoTIFF tiepoints");
            for point in tiepoints.as_chunks_mut::<6>().0 {
                for i in 0..2 {
                    point[i] = (point[i] - origin[i]) / scale[i];
                }
            }
            encoder.write_tag(Tag::ModelTiepointTag, tiepoints.as_slice())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Cursor;
    use tiff::decoder::{Decoder, DecodingResult};
    use tiff::encoder::colortype::Gray16;

    #[test]
    fn exports_a_polygon_with_less_detail_and_keeps_its_world_position() {
        let mut source = Cursor::new(Vec::new());
        let mut encoder = TiffEncoder::new(&mut source).unwrap();
        let mut image = encoder.new_image::<Gray16>(10, 10).unwrap();
        let tags = image.encoder();
        let keys = [
            1u16, 1, 0, 3, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, 32637,
        ];
        tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
        tags.write_tag(Tag::ModelPixelScaleTag, &[2.0_f64, 3.0, 0.0][..])
            .unwrap();
        tags.write_tag(
            Tag::ModelTiepointTag,
            &[0.0_f64, 0.0, 0.0, 100.0, 200.0, 0.0][..],
        )
        .unwrap();
        tags.write_tag(Tag::GdalNodata, "65535").unwrap();
        let mut pixels = [350u16; 100];
        pixels[20..30].fill(u16::MAX);
        for row in pixels.as_chunks_mut::<10>().0 {
            row[8] = u16::MAX;
        }
        pixels[44] = 1001;
        pixels[46] = 2002;
        pixels[66] = 3003;
        image.write_data(&pixels).unwrap();
        let raster = Raster::index(source.into_inner().into()).unwrap();
        let mask = Mask::new(&[[1.0, 1.0], [9.0, 1.0], [9.0, 9.0]]).unwrap();

        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("crop.tif");
        raster.export(Some(&mask), [4, 4], &output, |_| {}).unwrap();
        assert!(raster.export(Some(&mask), [4, 4], &output, |_| {}).is_err());

        let mut decoder = Decoder::new(File::open(&output).unwrap()).unwrap();
        assert_eq!(decoder.dimensions().unwrap(), (4, 4));
        assert_eq!(
            decoder.get_tag_u16_vec(Tag::GeoKeyDirectoryTag).unwrap(),
            keys
        );
        assert_eq!(decoder.get_tag_u16_vec(Tag::ExtraSamples).unwrap(), [2]);
        assert_eq!(
            decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag).unwrap(),
            [4.0, 6.0, 0.0]
        );
        assert_eq!(
            decoder.get_tag_f64_vec(Tag::ModelTiepointTag).unwrap(),
            [-0.5, -0.5, 0.0, 100.0, 200.0, 0.0]
        );
        let DecodingResult::U16(pixels) = decoder.read_image().unwrap() else {
            panic!("expected 16-bit samples");
        };
        let mut expected = [[0; 4]; 16];
        expected[5] = [1001, 1001, 1001, u16::MAX];
        expected[6] = [2002, 2002, 2002, u16::MAX];
        expected[10] = [3003, 3003, 3003, u16::MAX];
        assert_eq!(pixels, expected.concat());
        assert_eq!(Raster::open(&output).unwrap().levels[0].size(), [4, 4]);

        let whole = directory.path().join("whole.tif");
        raster.export(None, [5, 5], &whole, |_| {}).unwrap();
        let mut decoder = Decoder::new(File::open(&whole).unwrap()).unwrap();
        assert_eq!(decoder.dimensions().unwrap(), (5, 5));
        assert_eq!(
            decoder.get_tag_f64_vec(Tag::ModelTiepointTag).unwrap(),
            [0.0, 0.0, 0.0, 100.0, 200.0, 0.0]
        );
        let DecodingResult::U16(pixels) = decoder.read_image().unwrap() else {
            panic!("expected 16-bit samples");
        };
        assert_eq!(&pixels[..4], [350, 350, 350, u16::MAX]);

        let empty = Mask::new(&[[1.0, 2.0], [9.0, 2.0], [9.0, 3.0], [1.0, 3.0]]).unwrap();
        let output = directory.path().join("empty.tif");
        assert!(raster
            .export(Some(&empty), [8, 1], &output, |_| {})
            .is_err());
        assert!(!output.exists());
    }
}
