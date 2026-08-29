# ocrpdf

Add a searchable OCR text layer to image-based PDFs, using the macOS Vision framework.

Scanned or image-only PDFs go in, the same PDF comes out with an invisible text layer on top — so you can search, select, and copy the text. Page images are never re-encoded: output size ≈ input size.

Vision's recognition is fast, fully local, and highly accurate for Japanese and English (and other languages Vision supports).

## Requirements

- macOS (uses the Vision and Core Graphics frameworks)
- Rust toolchain to build

## Install

```sh
cargo install --git https://github.com/dorakemon/ocrpdf
```

## Usage

```sh
ocrpdf input.pdf                     # writes input.ocr.pdf
ocrpdf input.pdf -o searchable.pdf
ocrpdf input.pdf -l en-US            # recognition languages (default: ja-JP,en-US)
ocrpdf input.pdf --dpi 200 --fast    # trade accuracy for speed
```

Options:

| Flag | Default | Description |
| --- | --- | --- |
| `-o, --output` | `<input>.ocr.pdf` | Output path |
| `-l, --langs` | `ja-JP,en-US` | Recognition languages, priority order |
| `--dpi` | `300` | Resolution pages are rendered at for OCR |
| `--fast` | off | Vision's fast recognition level instead of accurate |
| `--min-confidence` | `0.3` | Drop observations below this confidence |

## How it works

1. Each page is rendered to a bitmap with Core Graphics.
2. The bitmap is recognized with `VNRecognizeTextRequest` (accurate level, language correction on).
3. An extra content stream is appended to the original page: each recognized line is drawn in invisible text rendering mode (`3 Tr`), positioned and horizontally scaled to match its bounding box.
4. The text layer uses a non-embedded CID font (`HeiseiKakuGo-W5`, `UniJIS-UCS2-H`), so nothing is embedded and the original page content is untouched.

## Limitations

- macOS only.
- Encrypted PDFs are not supported.
- Pages with `/Rotate` are processed but the text layer may be misaligned (a warning is printed).
- Vertical (tategaki) text is recognized but the layer is placed as horizontal lines.

## License

MIT
