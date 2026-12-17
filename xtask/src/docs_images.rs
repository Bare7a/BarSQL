// The README's and landing page's images, from docs/screenshots. The icons command writes the app icon's copies.
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, ExtendedColorType, RgbImage};

use crate::report;

// A phone's 2x screen needs 800 and a 1x laptop's hero 1280, where 640 alone sent the full-size image instead.
const WIDTHS: [u32; 3] = [640, 800, 1280];
// Link preview, cropped from the top of the first screenshot.
const PREVIEW: (u32, u32) = (1200, 630);
// The part of a screenshot each of the landing page's tour cards is about: card, screenshot, x, y, width and height.
const TOUR: [(&str, &str, [u32; 4]); 9] = [
    ("editor", "1", [366, 36, 780, 910]),
    ("builder", "15", [567, 236, 775, 760]),
    ("plans", "10", [366, 487, 700, 568]),
    ("algebra", "16", [752, 446, 778, 610]),
    ("data", "3", [366, 72, 780, 820]),
    ("results", "14", [366, 482, 740, 574]),
    ("schema", "13", [482, 148, 880, 908]),
    ("structure", "12", [366, 72, 800, 780]),
    ("import", "11", [580, 226, 760, 750]),
];

// The app's PNGs in `shots` replace the kept screenshots, losslessly.
pub fn keep(shots: &Path, root: &Path) -> Result<(), String> {
    let to = root.join("docs/screenshots");
    if to.exists() {
        fs::remove_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
    for path in files(shots, "png")? {
        let shot = image::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
        let kept = to.join(format!("{name}.webp"));
        write_webp(&kept, &shot.to_rgb8())?;
        report(&kept);
    }
    Ok(())
}

pub fn run(root: &Path) -> Result<(), String> {
    let docs = root.join("docs");
    let dir = docs.join("screenshots");
    // Not the copies written beside them.
    let shots: Vec<PathBuf> = files(&dir, "webp")?
        .into_iter()
        .filter(|path| path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| !stem.contains('-')))
        .collect();
    if shots.is_empty() {
        return Err(format!("no screenshots in {}", dir.display()));
    }
    for path in &shots {
        let shot = image::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
        for width in WIDTHS {
            let scaled = dir.join(format!("{name}-{width}.webp"));
            write_webp(&scaled, &scale(&shot, width))?;
            report(&scaled);
        }
        for (card, _, [x, y, width, height]) in TOUR.into_iter().filter(|(_, from, _)| *from == name) {
            let part = dir.join(format!("tour-{card}.webp"));
            write_webp(&part, &shot.crop_imm(x, y, width, height).into_rgb8())?;
            report(&part);
        }
        if name == "1" {
            let preview = scale(&shot, PREVIEW.0);
            let preview = imageops::crop_imm(&preview, 0, 0, PREVIEW.0, PREVIEW.1).to_image();
            let out = docs.join("preview.jpg");
            JpegEncoder::new_with_quality(create(&out)?, 88)
                .encode_image(&preview)
                .map_err(|e| format!("{}: {e}", out.display()))?;
            report(&out);
        }
    }
    Ok(())
}

fn files(dir: &Path, extension: &str) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .collect();
    files.sort();
    Ok(files)
}

fn write_webp(path: &Path, image: &RgbImage) -> Result<(), String> {
    WebPEncoder::new_lossless(create(path)?)
        .encode(image.as_raw(), image.width(), image.height(), ExtendedColorType::Rgb8)
        .map_err(|e| format!("{}: {e}", path.display()))
}

// Catmull-Rom, which the image crate widens by the scale, so every source pixel counts.
fn scale(image: &DynamicImage, width: u32) -> RgbImage {
    let height = (u64::from(image.height()) * u64::from(width) / u64::from(image.width())) as u32;
    image.resize_exact(width, height, FilterType::CatmullRom).into_rgb8()
}

fn create(path: &Path) -> Result<BufWriter<File>, String> {
    File::create(path).map(BufWriter::new).map_err(|e| format!("{}: {e}", path.display()))
}
