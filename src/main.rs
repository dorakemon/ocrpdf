//! ocrpdf — add a searchable OCR text layer to image-based PDFs using Apple Vision.
//!
//! Each page is rendered with Core Graphics, recognized with the Vision
//! framework, and an invisible text layer is appended to the original page
//! content. Page images are never re-encoded, so output size ≈ input size.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_core_foundation::{CFRetained, CFString, CFURL, CFURLPathStyle, CGRect};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGPDFBox, CGPDFDocument, CGPDFPage,
};
use objc2_foundation::{NSArray, NSDictionary, NSString};
use objc2_vision::{
    VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

/// Type0 font resource name for the OCR layer; distinctive to avoid clashes
/// with resource names already used by the page.
const FONT_KEY: &str = "FOcrVision";

#[derive(Parser)]
#[command(version, about = "Add a searchable OCR text layer to an image-based PDF (macOS)")]
struct Cli {
    /// Input PDF
    input: PathBuf,

    /// Output PDF (default: <input>.ocr.pdf)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Recognition languages in priority order (comma-separated)
    #[arg(short, long, default_value = "ja-JP,en-US", value_delimiter = ',')]
    langs: Vec<String>,

    /// Rendering resolution used for OCR
    #[arg(long, default_value_t = 300.0)]
    dpi: f64,

    /// Use the fast recognition level instead of accurate
    #[arg(long)]
    fast: bool,

    /// Drop observations below this confidence (0.0-1.0)
    #[arg(long, default_value_t = 0.3)]
    min_confidence: f32,
}

struct Word {
    text: String,
    /// Bounding box in normalized page coordinates, origin bottom-left.
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn render_page(page: &CGPDFPage, rect: CGRect, dpi: f64) -> Result<CFRetained<CGImage>, String> {
    let scale = dpi / 72.0;
    let width = (rect.size.width * scale).ceil() as usize;
    let height = (rect.size.height * scale).ceil() as usize;
    let color_space = CGColorSpace::new_device_rgb().ok_or("failed to create color space")?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            0,
            Some(&color_space),
            CGImageAlphaInfo::NoneSkipLast.0,
        )
    }
    .ok_or("failed to create bitmap context")?;

    CGContext::set_rgb_fill_color(Some(&ctx), 1.0, 1.0, 1.0, 1.0);
    CGContext::fill_rect(
        Some(&ctx),
        CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(width as f64, height as f64),
        ),
    );
    CGContext::scale_ctm(Some(&ctx), scale, scale);
    CGContext::translate_ctm(Some(&ctx), -rect.origin.x, -rect.origin.y);
    CGContext::draw_pdf_page(Some(&ctx), Some(page));

    CGBitmapContextCreateImage(Some(&ctx)).ok_or_else(|| "failed to create image".into())
}

fn recognize(image: &CGImage, cli: &Cli) -> Result<Vec<Word>, String> {
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &NSDictionary::new(),
        )
    };

    let request = VNRecognizeTextRequest::new();
    let level = if cli.fast {
        VNRequestTextRecognitionLevel::Fast
    } else {
        VNRequestTextRecognitionLevel::Accurate
    };
    let langs: Vec<Retained<NSString>> = cli.langs.iter().map(|l| NSString::from_str(l)).collect();
    request.setRecognitionLevel(level);
    request.setRecognitionLanguages(&NSArray::from_retained_slice(&langs));
    request.setUsesLanguageCorrection(true);

    let request_ref: &VNRequest = &request;
    let requests = NSArray::from_slice(&[request_ref]);
    handler
        .performRequests_error(&requests)
        .map_err(|e| e.localizedDescription().to_string())?;

    let mut words = Vec::new();
    if let Some(results) = request.results() {
        for obs in results.iter() {
            let Some(candidate) = obs.topCandidates(1).firstObject() else {
                continue;
            };
            if candidate.confidence() < cli.min_confidence {
                continue;
            }
            let text = candidate.string().to_string();
            if text.trim().is_empty() {
                continue;
            }
            let b = unsafe { obs.boundingBox() };
            words.push(Word {
                text,
                x: b.origin.x,
                y: b.origin.y,
                w: b.size.width,
                h: b.size.height,
            });
        }
    }
    Ok(words)
}

/// Approximate advance width in 1/1000 em for a UniJIS-UCS2-H encoded string:
/// ASCII and halfwidth katakana are half-width, everything else full-width.
fn estimated_width_units(text: &str) -> u32 {
    text.chars()
        .map(|c| match c as u32 {
            0x20..=0x7E | 0xFF61..=0xFF9F => 500,
            _ => 1000,
        })
        .sum()
}

/// UCS-2BE hex string for a PDF text operand; non-BMP characters become
/// U+3000 so offsets stay aligned with the estimated width.
fn ucs2_hex(text: &str) -> String {
    let mut s = String::with_capacity(text.len() * 4);
    for c in text.chars() {
        let cp = c as u32;
        let unit = if cp <= 0xFFFF { cp as u16 } else { 0x3000 };
        s.push_str(&format!("{unit:04X}"));
    }
    s
}

/// Content stream drawing every word as invisible text in page user space.
fn overlay_content(words: &[Word], rect: CGRect) -> Vec<u8> {
    let mut ops = String::from("q BT 3 Tr\n");
    for w in words {
        let size = (w.h * rect.size.height).max(1.0);
        let x = rect.origin.x + w.x * rect.size.width;
        let y = rect.origin.y + w.y * rect.size.height;
        let box_width = w.w * rect.size.width;
        let est = estimated_width_units(&w.text) as f64 / 1000.0 * size;
        let tz = if est > 0.0 { box_width / est * 100.0 } else { 100.0 };
        // baseline slightly above the box bottom to leave room for descenders
        ops.push_str(&format!(
            "/{FONT_KEY} {size:.2} Tf {tz:.2} Tz 1 0 0 1 {x:.2} {y:.2} Tm <{}> Tj\n",
            ucs2_hex(&w.text),
            y = y + 0.18 * size,
        ));
    }
    ops.push_str("ET Q");
    ops.into_bytes()
}

/// Non-embedded Adobe-Japan1 CID font; viewers substitute a local font.
/// Fine for an invisible layer that only needs to be searchable.
fn add_ocr_font(doc: &mut Document) -> ObjectId {
    let descriptor = doc.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "HeiseiKakuGo-W5",
        "Flags" => 4,
        "FontBBox" => vec![(-92).into(), (-250).into(), 1010.into(), 920.into()],
        "ItalicAngle" => 0,
        "Ascent" => 920,
        "Descent" => -250,
        "CapHeight" => 920,
        "StemV" => 72,
    });
    let descendant = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType0",
        "BaseFont" => "HeiseiKakuGo-W5",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Japan1"),
            "Supplement" => 2,
        },
        "FontDescriptor" => descriptor,
        "DW" => 1000,
    });
    doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "HeiseiKakuGo-W5",
        "Encoding" => "UniJIS-UCS2-H",
        "DescendantFonts" => vec![descendant.into()],
    })
}

/// Resources may live on the page or be inherited through the Pages tree.
fn resolve_resources(doc: &Document, page_id: ObjectId) -> Dictionary {
    let mut current = page_id;
    loop {
        let Ok(dict) = doc.get_dictionary(current) else {
            return Dictionary::new();
        };
        match dict.get(b"Resources") {
            Ok(Object::Dictionary(d)) => return d.clone(),
            Ok(Object::Reference(r)) => {
                return doc.get_dictionary(*r).cloned().unwrap_or_default();
            }
            _ => match dict.get(b"Parent") {
                Ok(Object::Reference(parent)) => current = *parent,
                _ => return Dictionary::new(),
            },
        }
    }
}

fn attach_overlay(
    doc: &mut Document,
    page_id: ObjectId,
    font_id: ObjectId,
    content: Vec<u8>,
) -> Result<(), String> {
    let stream_id = doc.add_object(Stream::new(Dictionary::new(), content));

    // Page-local resources with the OCR font added; replacing inherited
    // resources with this copy keeps the original content's lookups working.
    let mut resources = resolve_resources(doc, page_id);
    let mut fonts = match resources.get(b"Font") {
        Ok(Object::Dictionary(d)) => d.clone(),
        Ok(Object::Reference(r)) => doc.get_dictionary(*r).cloned().unwrap_or_default(),
        _ => Dictionary::new(),
    };
    fonts.set(FONT_KEY, font_id);
    resources.set("Font", fonts);

    let page = doc
        .get_dictionary_mut(page_id)
        .map_err(|e| format!("page dictionary: {e}"))?;
    page.set("Resources", resources);

    let contents = match page.get(b"Contents") {
        Ok(Object::Reference(r)) => vec![Object::Reference(*r), stream_id.into()],
        Ok(Object::Array(a)) => {
            let mut a = a.clone();
            a.push(stream_id.into());
            a
        }
        _ => vec![stream_id.into()],
    };
    page.set("Contents", contents);
    Ok(())
}

fn run(cli: &Cli) -> Result<(), String> {
    let input = cli.input.canonicalize().map_err(|e| format!("{}: {e}", cli.input.display()))?;
    let output = cli.output.clone().unwrap_or_else(|| {
        let stem = cli.input.file_stem().unwrap_or_default().to_string_lossy();
        cli.input.with_file_name(format!("{stem}.ocr.pdf"))
    });

    let url = CFURL::with_file_system_path(
        None,
        Some(&CFString::from_str(&input.to_string_lossy())),
        CFURLPathStyle::CFURLPOSIXPathStyle,
        false,
    )
    .ok_or("failed to build file URL")?;
    let cg_doc = CGPDFDocument::with_url(Some(&url)).ok_or("failed to open PDF (Core Graphics)")?;
    if CGPDFDocument::is_encrypted(Some(&cg_doc)) {
        return Err("encrypted PDFs are not supported".into());
    }

    let mut doc = Document::load(&input).map_err(|e| format!("failed to parse PDF: {e}"))?;
    let pages = doc.get_pages();
    let n_pages = CGPDFDocument::number_of_pages(Some(&cg_doc));
    if pages.len() != n_pages {
        return Err(format!(
            "page count mismatch: lopdf {} vs Core Graphics {}",
            pages.len(),
            n_pages
        ));
    }

    let font_id = add_ocr_font(&mut doc);

    for (page_no, page_id) in pages {
        let i = page_no as usize;
        let page =
            CGPDFDocument::page(Some(&cg_doc), i).ok_or(format!("failed to load page {i}"))?;
        let rotation = CGPDFPage::rotation_angle(Some(&page));
        if rotation != 0 {
            eprintln!("[{i}/{n_pages}] WARN /Rotate {rotation}: text layer may be misaligned");
        }
        let rect = CGPDFPage::box_rect(Some(&page), CGPDFBox::CropBox);

        let image = render_page(&page, rect, cli.dpi)?;
        let words = recognize(&image, cli)?;
        attach_overlay(&mut doc, page_id, font_id, overlay_content(&words, rect))?;
        eprintln!("[{i}/{n_pages}] {} text blocks", words.len());
    }

    doc.save(&output).map_err(|e| format!("{}: {e}", output.display()))?;
    eprintln!("saved: {}", output.display());
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
