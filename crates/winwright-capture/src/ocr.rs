//! Text from pixels with Windows' built-in OCR (Windows.Media.Ocr), for apps whose accessibility
//! tree lacks it (games, canvases, video). Runs on the capture worker; pixels never leave it.

use windows::Foundation::Rect;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use winwright_contracts::capture::{ScreenText, TextLine, TextWord};
use winwright_contracts::geometry::{PhysicalPoint, PhysicalRect};
use winwright_contracts::{WinwrightError, WinwrightResult};

use crate::com::platform;
use crate::raster::Bgra;

fn unavailable(reason: impl Into<String>) -> WinwrightError {
    WinwrightError::BackendUnavailable {
        backend: "Windows OCR".into(),
        reason: reason.into(),
    }
}

/// A word's box (image pixels, fractional) on the desktop.
fn on_desktop(r: Rect, origin: PhysicalPoint) -> PhysicalRect {
    let left = origin.x + r.X.floor() as i32;
    let top = origin.y + r.Y.floor() as i32;
    let right = origin.x + (r.X + r.Width).ceil() as i32;
    let bottom = origin.y + (r.Y + r.Height).ceil() as i32;
    PhysicalRect::new(left, top, right.max(left + 1), bottom.max(top + 1))
}

fn union(a: PhysicalRect, b: PhysicalRect) -> PhysicalRect {
    PhysicalRect::new(
        a.left.min(b.left),
        a.top.min(b.top),
        a.right.max(b.right),
        a.bottom.max(b.bottom),
    )
}

fn engine_tag(engine: &OcrEngine) -> String {
    engine
        .RecognizerLanguage()
        .and_then(|l| l.LanguageTag())
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn non_whitespace_chars(text: &ScreenText) -> usize {
    text.lines
        .iter()
        .flat_map(|l| l.text.chars())
        .filter(|c| !c.is_whitespace())
        .count()
}

fn should_try_fallback(primary: &ScreenText, other_langs_available: bool) -> bool {
    other_langs_available && non_whitespace_chars(primary) < 16
}

fn choose_best_text(
    primary: ScreenText,
    fallbacks: impl IntoIterator<Item = ScreenText>,
) -> ScreenText {
    let mut best = primary;
    let mut best_score = non_whitespace_chars(&best);
    for candidate in fallbacks {
        let score = non_whitespace_chars(&candidate);
        if score > best_score {
            best = candidate;
            best_score = score;
        }
    }
    best
}

fn run_engine(
    engine: &OcrEngine,
    bitmap: &SoftwareBitmap,
    origin: PhysicalPoint,
) -> WinwrightResult<ScreenText> {
    let result = engine
        .RecognizeAsync(bitmap)
        .and_then(|op| op.join())
        .map_err(|e| platform("OcrEngine::RecognizeAsync", &e))?;
    let language = engine_tag(engine);
    let mut lines = Vec::new();
    for line in result
        .Lines()
        .map_err(|e| platform("OcrResult::Lines", &e))?
    {
        let mut words = Vec::new();
        for word in line.Words().map_err(|e| platform("OcrLine::Words", &e))? {
            let (Ok(text), Ok(rect)) = (word.Text(), word.BoundingRect()) else {
                continue;
            };
            words.push(TextWord {
                text: text.to_string(),
                bounds: on_desktop(rect, origin),
            });
        }
        let Some(bounds) = words.iter().map(|w| w.bounds).reduce(union) else {
            continue;
        };
        lines.push(TextLine {
            text: line.Text().map(|t| t.to_string()).unwrap_or_default(),
            bounds,
            words,
        });
    }
    Ok(ScreenText { language, lines })
}

/// Returns the BCP-47 language tags of installed Windows OCR recognizer packs.
pub fn available_languages() -> Vec<String> {
    OcrEngine::AvailableRecognizerLanguages()
        .ok()
        .map(|list| {
            list.into_iter()
                .filter_map(|lang| lang.LanguageTag().ok().map(|t| t.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Reads the text in `image`, whose top-left pixel is `origin` on the desktop.
/// Uses user profile languages first, then falls back to other installed recognizer languages
/// when unavailable or when the primary pass yields empty/sparse text (e.g. non-Latin UI).
pub fn recognize(image: &Bgra, origin: PhysicalPoint) -> WinwrightResult<ScreenText> {
    let max = OcrEngine::MaxImageDimension().unwrap_or(0);
    if max > 0 && (image.width > max || image.height > max) {
        return Err(WinwrightError::invalid(format!(
            "{}x{} is larger than OCR reads ({max} px a side): read a window or region",
            image.width, image.height
        )));
    }
    let available: Vec<_> = OcrEngine::AvailableRecognizerLanguages()
        .ok()
        .map(|list| list.into_iter().collect())
        .unwrap_or_default();
    let primary_engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .ok()
        .or_else(|| {
            available
                .iter()
                .find_map(|lang| OcrEngine::TryCreateFromLanguage(lang).ok())
        });
    let Some(primary_engine) = primary_engine else {
        return Err(unavailable(
            "no OCR language is installed (Settings > Time & language > Language)",
        ));
    };
    let primary_tag = engine_tag(&primary_engine);
    let buffer = CryptographicBuffer::CreateFromByteArray(&image.pixels)
        .map_err(|e| platform("CryptographicBuffer::CreateFromByteArray", &e))?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        image.width as i32,
        image.height as i32,
        BitmapAlphaMode::Ignore,
    )
    .map_err(|e| platform("SoftwareBitmap::CreateCopyWithAlphaFromBuffer", &e))?;
    let primary = run_engine(&primary_engine, &bitmap, origin)?;
    let other_langs: Vec<_> = available
        .into_iter()
        .filter(|lang| {
            lang.LanguageTag()
                .map(|t| !t.to_string().eq_ignore_ascii_case(&primary_tag))
                .unwrap_or(false)
        })
        .collect();
    if !should_try_fallback(&primary, !other_langs.is_empty()) {
        return Ok(primary);
    }
    let fallbacks = other_langs.iter().filter_map(|lang| {
        let engine = OcrEngine::TryCreateFromLanguage(lang).ok()?;
        run_engine(&engine, &bitmap, origin).ok()
    });
    Ok(choose_best_text(primary, fallbacks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(lang: &str, text: &str) -> ScreenText {
        ScreenText {
            language: lang.into(),
            lines: if text.is_empty() {
                vec![]
            } else {
                vec![TextLine {
                    text: text.into(),
                    bounds: PhysicalRect::new(0, 0, 10, 10),
                    words: vec![],
                }]
            },
        }
    }

    #[test]
    fn word_boxes_cover_their_fractional_pixels_on_the_desktop() {
        let r = Rect {
            X: 10.4,
            Y: 2.6,
            Width: 20.2,
            Height: 0.1,
        };
        let b = on_desktop(r, PhysicalPoint { x: -100, y: 50 });
        assert_eq!((b.left, b.top, b.right, b.bottom), (-90, 52, -69, 53));
    }

    #[test]
    fn ocr_fallback_prefers_richer_recognized_text() {
        let empty = sample("en-US", "");
        assert!(should_try_fallback(&empty, true));
        assert!(!should_try_fallback(&empty, false));
        let full = sample("en-US", "This window already has plenty of text");
        assert!(!should_try_fallback(&full, true));
        let sparse = sample("en-US", "OK");
        assert!(should_try_fallback(&sparse, true));
        let jp = sample("ja-JP", "ファイル 編集 表示 ヘルプ");
        let picked = choose_best_text(sparse, [jp.clone()]);
        assert_eq!(picked.language, jp.language);
    }
}
