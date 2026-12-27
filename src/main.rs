use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

mod telemetry;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tracing::Instrument;

const RADICALS: &str = include_str!("../data/radical.yaml");
const COMPONENT_VARIANTS: &str = include_str!("../data/component_variants.txt");
const RADICAL_VARIANTS: &str = include_str!("../data/radical_variants.txt");
const JP_VARIANTS: &str = include_str!("../data/jp_variants.txt");
const CHAR_VARIANTS: &str = include_str!("../data/char_variants.txt");
const IDS_STRUCT: &str = include_str!("../data/ids_struct.txt");
const STROKES: &str = include_str!("../data/stoke.dat");
include!(concat!(env!("OUT_DIR"), "/zuci_table.rs"));
include!(concat!(env!("OUT_DIR"), "/pinyin_table.rs"));
const MAX_INPUT_CHARS: usize = 8;
const MAX_LOOKUP_CHARS: usize = 204;
const MAX_RESULTS: usize = 100;
const MAX_VARIANTS: usize = 20;
const ASCII_UPLOAD_MAX_BYTES: usize = 4 * 1024 * 1024;
const ASCII_MAX_PIXELS: u64 = 4_000_000;
const ASCII_DEFAULT_COLUMNS: usize = 120;
const ASCII_MIN_COLUMNS: usize = 40;
const ASCII_MAX_COLUMNS: usize = 170;
const ASCII_GRAYS: &[u8] = b"@w#$kdtji. ";

#[derive(Clone, Debug)]
struct Entry {
    word: String,
    parts: Vec<String>,
    search_parts: Vec<String>,
    leaf_parts: Vec<String>,
    strokes_after_radical: u32,
}

#[derive(Clone, Debug, Default)]
struct Structure {
    name: String,
    parts: Vec<String>,
}

#[derive(Clone, Default)]
struct Dictionary {
    entries: Vec<Entry>,
    exact: HashMap<String, Vec<usize>>,
    by_part: HashMap<String, Vec<usize>>,
    by_word: HashMap<String, usize>,
    component_variants: HashMap<String, Vec<String>>,
    char_variants: HashMap<String, Vec<String>>,
    structures: HashMap<String, Structure>,
    strokes: HashMap<String, u32>,
    grades: HashMap<&'static str, &'static str>,
}

#[derive(Clone)]
struct AppState {
    dictionary: Arc<Dictionary>,
    ascii_img_slot: Arc<tokio::sync::Semaphore>,
}

#[derive(Deserialize)]
struct SearchQuery {
    parts: Option<String>,
}

#[derive(Deserialize)]
struct TextQuery {
    text: Option<String>,
}

#[derive(Serialize, Debug, PartialEq)]
struct Word {
    word: String,
    pinyin: String,
    codepoint: String,
    parts: Vec<String>,
    structure: Option<String>,
    simple_parts: Vec<String>,
    glyph_url: Option<String>,
}

#[derive(Serialize)]
struct SearchResponse {
    parts: String,
    exact: Vec<Word>,
    partial: Vec<Word>,
    variants: Vec<Word>,
    character_variants: Vec<Word>,
    single_word: Option<Word>,
}

#[derive(Serialize)]
struct CharacterWord {
    word: String,
    bushou: String,
    exclude_bushou: String,
    exclude_bushou_stroke: u32,
    pinyin: String,
    zuci: [&'static str; 2],
}

#[derive(Serialize)]
struct CharacterResponse {
    text: String,
    words: Vec<CharacterWord>,
}

#[derive(Serialize)]
struct GradeResponse {
    grade: String,
    text: String,
    words: Vec<CharacterWord>,
}

#[derive(Serialize)]
struct PinyinCharacter {
    character: String,
    pinyin: String,
}

#[derive(Serialize)]
struct PinyinResponse {
    text: String,
    truncated: bool,
    characters: Vec<PinyinCharacter>,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
}

#[derive(Serialize)]
struct AsciiImageResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    info: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    columns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[tokio::main]
async fn main() {
    let telemetry = telemetry::init();
    let state = AppState {
        dictionary: Arc::new(Dictionary::load()),
        // Image decoding and ASCII conversion are deliberately serialized so a
        // burst of uploads cannot multiply the process's peak memory usage.
        ascii_img_slot: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    let app = Router::new()
        .route("/healthz", get(health))
        .route("/v1/zuzi", get(search))
        .route("/v1/hanzi", get(lookup_characters))
        .route("/v1/grades/{grade}", get(lookup_grade))
        .route("/v1/pinyin", get(lookup_pinyin))
        .route("/tool/asciiimg/exec", post(ascii_image))
        .layer(DefaultBodyLimit::max(ASCII_UPLOAD_MAX_BYTES))
        .with_state(state)
        .layer(middleware::from_fn(cors))
        .layer(middleware::from_fn(observe_request));

    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8080);
    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .expect("bind HTTP listener");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("serve HTTP requests");

    if let Some(provider) = telemetry {
        provider.shutdown();
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn health() -> &'static str {
    "ok"
}

async fn observe_request(request: axum::extract::Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let span = tracing::info_span!(
        "http.server.request",
        otel.kind = "server",
        http.request.method = %method,
        http.route = %path,
        url.path = %path,
        http.response.status_code = tracing::field::Empty,
    );
    let started = std::time::Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status().as_u16();
    span.record("http.response.status_code", status);
    telemetry::record_request(&method, &path, status, started.elapsed());

    if response.status().is_server_error() {
        tracing::error!(parent: &span, duration_ms = started.elapsed().as_secs_f64() * 1_000.0, "request failed");
    } else {
        tracing::info!(parent: &span, duration_ms = started.elapsed().as_secs_f64() * 1_000.0, "request completed");
    }
    response
}

async fn search(State(state): State<AppState>, Query(query): Query<SearchQuery>) -> Response {
    let dictionary = &state.dictionary;
    let Some(raw) = query.parts else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "the parts query parameter is required",
        );
    };
    let parts = parse_codepoint(raw.trim()).unwrap_or_else(|| raw.trim().to_owned());
    if parts.is_empty() || parts.chars().count() > MAX_INPUT_CHARS {
        return api_error(
            StatusCode::BAD_REQUEST,
            "parts must contain 1 to 8 supported Han characters",
        );
    }
    if !dictionary.supports(&parts) {
        tracing::warn!(%parts, "unsupported component in parts");
        return api_error(
            StatusCode::BAD_REQUEST,
            "parts contains an unsupported component",
        );
    }

    let (exact, partial) = dictionary.search(&parts);
    let exact_words = dictionary.words_for(exact.iter().copied());
    let partial_words = dictionary.words_for(partial.iter().copied());
    let variants = dictionary.exact_variants(&exact, &partial);
    let character_variants = if parts.chars().count() == 1 {
        dictionary.character_variants(&parts)
    } else {
        Vec::new()
    };
    let single_word = (parts.chars().count() == 1).then(|| dictionary.word_for_char(&parts));
    if exact_words.is_empty()
        && partial_words.is_empty()
        && variants.is_empty()
        && character_variants.is_empty()
    {
        tracing::info!(%parts, "no results for parts");
    }

    let mut response = Json(SearchResponse {
        parts,
        exact: exact_words,
        partial: partial_words,
        variants,
        character_variants,
        single_word,
    })
    .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300, s-maxage=86400"),
    );
    response
}

async fn lookup_characters(
    State(state): State<AppState>,
    Query(query): Query<TextQuery>,
) -> Response {
    let dictionary = &state.dictionary;
    let Some(text) = query.text else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "the text query parameter is required",
        );
    };
    let text = han_characters(&text);
    if text.is_empty() || text.chars().count() > MAX_LOOKUP_CHARS {
        return api_error(
            StatusCode::BAD_REQUEST,
            "text must contain 1 to 204 Han characters",
        );
    }
    cached_json(CharacterResponse {
        words: dictionary.character_words(&text),
        text,
    })
}

async fn lookup_grade(State(state): State<AppState>, Path(grade): Path<String>) -> Response {
    let dictionary = &state.dictionary;
    let Some(source) = dictionary.grades.get(grade.as_str()) else {
        return api_error(StatusCode::NOT_FOUND, "unknown grade");
    };
    let text = han_characters(source);
    cached_json(GradeResponse {
        grade,
        words: dictionary.character_words(&text),
        text,
    })
}

async fn lookup_pinyin(Query(query): Query<TextQuery>) -> Response {
    let Some(raw) = query.text else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "the text query parameter is required",
        );
    };
    let truncated = raw.chars().count() > MAX_LOOKUP_CHARS;
    let text: String = raw.chars().take(MAX_LOOKUP_CHARS).collect();
    cached_json(PinyinResponse {
        characters: text
            .chars()
            .map(|character| PinyinCharacter {
                character: character.to_string(),
                pinyin: pinyin_of(character),
            })
            .collect(),
        text,
        truncated,
    })
}

async fn ascii_image(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    let mut columns = ASCII_DEFAULT_COLUMNS;
    let mut image = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("columns") {
            if let Ok(value) = field.text().await {
                columns = value
                    .parse::<usize>()
                    .unwrap_or(ASCII_DEFAULT_COLUMNS)
                    .clamp(ASCII_MIN_COLUMNS, ASCII_MAX_COLUMNS);
            }
        } else if image.is_none() && field.file_name().is_some() {
            match field.bytes().await {
                Ok(bytes) => image = Some(bytes.to_vec()),
                Err(error) => return ascii_error(error.to_string()),
            }
        }
    }

    let Some(image) = image else {
        return ascii_error("没有找到图片".to_owned());
    };
    if image.len() > ASCII_UPLOAD_MAX_BYTES {
        return ascii_error("图片不能超过 4MB".to_owned());
    }

    // Do not queue request bodies: they have already been accepted. A busy
    // converter returns promptly, matching the former web handler's behavior.
    let Ok(slot) = state.ascii_img_slot.try_acquire_owned() else {
        return ascii_error("服务器繁忙，请稍后重试".to_owned());
    };
    let conversion = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        image_to_ascii(&image, columns)
    })
    .await;

    match conversion {
        Ok(Ok(info)) => Json(AsciiImageResponse {
            info: Some(info),
            columns: Some(columns),
            error: None,
        })
        .into_response(),
        Ok(Err(error)) => ascii_error(error),
        Err(error) => ascii_error(format!("图片转换失败：{error}")),
    }
}

fn ascii_error(error: String) -> Response {
    Json(AsciiImageResponse {
        info: None,
        columns: None,
        error: Some(error),
    })
    .into_response()
}

fn image_to_ascii(data: &[u8], columns: usize) -> Result<String, String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| error.to_string())?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > ASCII_MAX_PIXELS {
        return Err("图片尺寸过大".to_owned());
    }
    let image = image::load_from_memory(data)
        .map_err(|error| error.to_string())?
        .to_rgb8();
    let columns = columns.min(width as usize);
    if columns == 0 {
        return Err("图片尺寸无效".to_owned());
    }
    let block_width = (width as usize / columns).max(1);
    let block_height = block_width * 2;
    let rows = height as usize / block_height;
    let mut output = String::with_capacity(rows * (columns + 2));

    for row in 0..rows {
        for column in 0..columns {
            let x0 = column * block_width;
            let y0 = row * block_height;
            let block_width = block_width.min(width as usize - x0);
            let block_height = block_height.min(height as usize - y0);
            let mut gray_sum = 0_u64;
            for y in y0..y0 + block_height {
                for x in x0..x0 + block_width {
                    let [red, green, blue] = image.get_pixel(x as u32, y as u32).0;
                    gray_sum += u64::from(red) * 257 * 3 / 10
                        + u64::from(green) * 257 * 59 / 100
                        + u64::from(blue) * 257 * 11 / 100;
                }
            }
            let gray = gray_sum / (block_width * block_height) as u64;
            let index = (gray / 5_958).min((ASCII_GRAYS.len() - 1) as u64) as usize;
            output.push(ASCII_GRAYS[index] as char);
        }
        output.push_str("\r\n");
    }
    Ok(output)
}

fn cached_json<T: Serialize>(value: T) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300, s-maxage=86400"),
    );
    response
}

fn api_error(status: StatusCode, error: &'static str) -> Response {
    (status, Json(ErrorResponse { error })).into_response()
}

// The API is public, but browser access is deliberately limited to the site
// that consumes it. Non-browser callers can still use ordinary GET requests.
async fn cors(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if request.method() == Method::OPTIONS {
        let origin = request.headers().get(header::ORIGIN).cloned();
        let mut response = StatusCode::NO_CONTENT.into_response();
        if let Some(origin) = origin.filter(allowed_origin) {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, OPTIONS"),
            );
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            );
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Origin"));
        }
        return response;
    }
    let origin = request.headers().get(header::ORIGIN).cloned();
    let mut response = next.run(request).await;
    if let Some(origin) = origin.filter(allowed_origin) {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

fn allowed_origin(origin: &HeaderValue) -> bool {
    matches!(
        origin.to_str(),
        Ok("https://www.cyeam.com")
            | Ok("https://cyeam.com")
            | Ok("https://homework.cyeam.com")
            | Ok("http://127.0.0.1:8788")
    )
}

#[cfg(test)]
mod ascii_image_tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};
    use std::io::Cursor;

    #[test]
    fn ascii_conversion_uses_the_expected_ramp_and_line_endings() {
        let image = ImageBuffer::from_pixel(2, 2, Rgb([255, 255, 255]));
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image)
            .write_to(&mut encoded, ImageFormat::Png)
            .expect("encode test image");

        assert_eq!(
            image_to_ascii(&encoded.into_inner(), ASCII_DEFAULT_COLUMNS),
            Ok("  \r\n".to_owned())
        );
    }

    #[test]
    fn invalid_image_is_rejected() {
        assert!(image_to_ascii(b"not an image", ASCII_DEFAULT_COLUMNS).is_err());
    }
}

impl Dictionary {
    fn load() -> Self {
        let mut dictionary = Self::default();
        dictionary.strokes = STROKES
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('|');
                let _codepoint = fields.next()?;
                let character = fields.next()?;
                let strokes = fields.next()?.parse().ok()?;
                Some((character.to_owned(), strokes))
            })
            .collect();
        for line in RADICALS.lines() {
            let mut fields = line.split('\t');
            let Some(word) = fields.next().filter(|value| !value.is_empty()) else {
                continue;
            };
            let Some(parts) = fields.next() else { continue };
            let parts: Vec<String> = parts.split_whitespace().map(str::to_owned).collect();
            if parts.is_empty() {
                continue;
            }
            let index = dictionary.entries.len();
            let key = component_key(&parts);
            dictionary.exact.entry(key).or_default().push(index);
            for (position, part) in parts.iter().enumerate() {
                if !parts[..position].contains(part) {
                    dictionary
                        .by_part
                        .entry(part.clone())
                        .or_default()
                        .push(index);
                }
            }
            dictionary.by_word.entry(word.to_owned()).or_insert(index);
            let strokes_after_radical = parts
                .iter()
                .skip(1)
                .filter_map(|part| dictionary.strokes.get(part))
                .sum();
            dictionary.entries.push(Entry {
                word: word.to_owned(),
                parts,
                search_parts: Vec::new(),
                leaf_parts: Vec::new(),
                strokes_after_radical,
            });
        }
        // Decompositions are hierarchical (筭 = 竹+弄, 弄 = 王+廾), so a query
        // at one granularity must reach entries recorded at another. Expand
        // each part down to characters (expansion stops at any part whose own
        // decomposition contains a stroke like 一丨丿); the full union backs
        // partial matching, while the component-level leaves (which also stop
        // at widely used components like 王) back exact matching.
        let mut search_memo: HashMap<String, Vec<String>> = HashMap::new();
        let mut leaf_memo: HashMap<String, Vec<String>> = HashMap::new();
        for index in 0..dictionary.entries.len() {
            let parts = dictionary.entries[index].parts.clone();
            let mut search_parts = parts.clone();
            let mut seen: HashSet<String> = parts.iter().cloned().collect();
            for part in &parts {
                for piece in search_component_parts(part, &dictionary, &mut search_memo, 0) {
                    if seen.insert(piece.clone()) {
                        search_parts.push(piece);
                    }
                }
            }
            let leaf_parts: Vec<String> = parts
                .iter()
                .flat_map(|part| leaf_component_parts(part, &dictionary, &mut leaf_memo, 0))
                .collect();
            let leaf_key = component_key(&leaf_parts);
            if leaf_key != component_key(&parts) {
                dictionary.exact.entry(leaf_key).or_default().push(index);
            }
            for part in &search_parts {
                if !parts.contains(part) {
                    dictionary
                        .by_part
                        .entry(part.clone())
                        .or_default()
                        .push(index);
                }
            }
            let entry = &mut dictionary.entries[index];
            entry.search_parts = search_parts;
            entry.leaf_parts = leaf_parts;
        }
        dictionary.component_variants =
            variant_map(&[JP_VARIANTS, COMPONENT_VARIANTS, RADICAL_VARIANTS]);
        dictionary.char_variants = variant_map(&[CHAR_VARIANTS]);
        dictionary.structures = structure_map();
        dictionary.grades = grade_map();
        dictionary
    }

    fn supports(&self, parts: &str) -> bool {
        parts.chars().all(|character| {
            let part = character.to_string();
            // Single-character queries also serve "decompose this word" lookups,
            // so dictionary words that never act as a component must pass too.
            self.by_word.contains_key(&part)
                || self.by_part.contains_key(&part)
                || self
                    .component_candidates(&part)
                    .iter()
                    .any(|candidate| self.by_part.contains_key(candidate))
        })
    }

    fn component_candidates(&self, part: &str) -> Vec<String> {
        let mut candidates = vec![part.to_owned()];
        for variants in [
            self.component_variants.get(part),
            self.char_variants.get(part),
        ] {
            if let Some(variants) = variants {
                for value in variants {
                    if !candidates.contains(value) {
                        candidates.push(value.clone());
                    }
                }
            }
        }
        candidates
    }

    fn search(&self, parts: &str) -> (Vec<usize>, Vec<usize>) {
        let candidates: Vec<Vec<String>> = parts
            .chars()
            .map(|character| self.component_candidates(&character.to_string()))
            .collect();
        let mut exact = Vec::new();
        let mut seen = HashSet::new();
        self.exact_combinations(&candidates, 0, &mut Vec::new(), &mut seen, &mut exact);

        let mut smallest: Option<HashSet<usize>> = None;
        for candidates in &candidates {
            let indexes: HashSet<usize> = candidates
                .iter()
                .flat_map(|candidate| self.by_part.get(candidate).into_iter().flatten().copied())
                .collect();
            if indexes.is_empty() {
                return (exact, Vec::new());
            }
            if smallest
                .as_ref()
                .is_none_or(|current| indexes.len() < current.len())
            {
                smallest = Some(indexes);
            }
        }
        let mut partial: Vec<usize> = smallest
            .unwrap_or_default()
            .into_iter()
            .filter(|index| !seen.contains(&self.entries[*index].word))
            .filter(|index| {
                let entry = &self.entries[*index];
                candidates.iter().all(|choices| {
                    choices
                        .iter()
                        .any(|choice| entry.search_parts.contains(choice))
                })
            })
            .collect();
        // Duplicate dictionary rows share a part count; break ties by load order
        // so the deduplication below always keeps the same entry.
        partial.sort_by_key(|index| (self.entries[*index].parts.len(), *index));
        let mut partial_seen = HashSet::new();
        partial.retain(|index| partial_seen.insert(self.entries[*index].word.clone()));
        partial.truncate(MAX_RESULTS);
        (exact, partial)
    }

    fn exact_combinations(
        &self,
        candidates: &[Vec<String>],
        offset: usize,
        selected: &mut Vec<String>,
        seen: &mut HashSet<String>,
        output: &mut Vec<usize>,
    ) {
        if output.len() >= MAX_RESULTS {
            return;
        }
        if offset == candidates.len() {
            if let Some(indexes) = self.exact.get(&component_key(selected)) {
                for index in indexes {
                    if seen.insert(self.entries[*index].word.clone()) {
                        output.push(*index);
                        if output.len() >= MAX_RESULTS {
                            break;
                        }
                    }
                }
            }
            return;
        }
        for candidate in &candidates[offset] {
            selected.push(candidate.clone());
            self.exact_combinations(candidates, offset + 1, selected, seen, output);
            selected.pop();
            if output.len() >= MAX_RESULTS {
                break;
            }
        }
    }

    fn words_for(&self, indexes: impl Iterator<Item = usize>) -> Vec<Word> {
        indexes
            .map(|index| self.word_from_entry(&self.entries[index]))
            .collect()
    }

    fn word_for_char(&self, word: &str) -> Word {
        self.by_word
            .get(word)
            .map(|index| self.word_from_entry(&self.entries[*index]))
            .unwrap_or_else(|| self.word_without_parts(word))
    }

    fn character_variants(&self, word: &str) -> Vec<Word> {
        self.char_variants
            .get(word)
            .into_iter()
            .flatten()
            .take(MAX_VARIANTS)
            .map(|variant| self.word_for_char(variant))
            .collect()
    }

    fn exact_variants(&self, exact: &[usize], partial: &[usize]) -> Vec<Word> {
        let mut seen: HashSet<&str> = exact
            .iter()
            .chain(partial)
            .map(|index| self.entries[*index].word.as_str())
            .collect();
        let mut results = Vec::new();
        for index in exact {
            if let Some(variants) = self.char_variants.get(&self.entries[*index].word) {
                for variant in variants {
                    if seen.insert(variant) {
                        results.push(self.word_for_char(variant));
                        if results.len() == MAX_VARIANTS {
                            return results;
                        }
                    }
                }
            }
        }
        results
    }

    fn word_from_entry(&self, entry: &Entry) -> Word {
        let mut word = self.word_without_parts(&entry.word);
        word.parts = entry.parts.clone();
        if let Some(structure) = self.structures.get(&entry.word) {
            if structure.parts != word.parts {
                word.structure = Some(structure.name.clone());
                word.simple_parts = structure.parts.clone();
            }
        }
        word
    }

    fn word_without_parts(&self, word: &str) -> Word {
        let character = word.chars().next();
        let codepoint = character
            .map(|value| format!("U+{:04X}", value as u32))
            .unwrap_or_default();
        let glyph_url = character
            .filter(|value| *value > '\u{FFFF}')
            .map(|value| format!("https://glyphwiki.org/glyph/u{:x}.svg", value as u32));
        let pinyin = character.map(pinyin_of).unwrap_or_default();
        Word {
            word: word.to_owned(),
            pinyin,
            codepoint,
            parts: Vec::new(),
            structure: None,
            simple_parts: Vec::new(),
            glyph_url,
        }
    }

    fn character_words(&self, text: &str) -> Vec<CharacterWord> {
        text.chars()
            .map(|character| self.character_word(&character.to_string()))
            .collect()
    }

    fn character_word(&self, character: &str) -> CharacterWord {
        let pinyin = character.chars().next().map(pinyin_of).unwrap_or_default();
        let Some(index) = self.by_word.get(character) else {
            return CharacterWord {
                word: character.to_owned(),
                bushou: String::new(),
                exclude_bushou: String::new(),
                exclude_bushou_stroke: 0,
                pinyin,
                zuci: self.phrases_for(character),
            };
        };
        let entry = &self.entries[*index];
        CharacterWord {
            word: entry.word.clone(),
            bushou: entry.parts.first().cloned().unwrap_or_default(),
            exclude_bushou: entry
                .parts
                .iter()
                .skip(1)
                .cloned()
                .collect::<Vec<_>>()
                .join(" "),
            exclude_bushou_stroke: entry.strokes_after_radical,
            pinyin,
            zuci: self.phrases_for(character),
        }
    }

    fn phrases_for(&self, character: &str) -> [&'static str; 2] {
        character
            .chars()
            .next()
            .and_then(|ch| {
                ZUCI_TABLE
                    .binary_search_by_key(&ch, |&(key, _)| key)
                    .ok()
                    .map(|index| ZUCI_TABLE[index].1)
            })
            .unwrap_or(["", ""])
    }
}

fn pinyin_of(character: char) -> String {
    PINYIN_TABLE
        .binary_search_by_key(&character, |&(key, _)| key)
        .ok()
        .map(|index| PINYIN_TABLE[index].1.to_owned())
        .unwrap_or_default()
}

fn han_characters(text: &str) -> String {
    text.chars()
        .filter(|character| is_han(*character))
        .collect()
}

fn is_han(character: char) -> bool {
    matches!(character as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF |
        0x20000..=0x2EE5D | 0x2F800..=0x2FA1F | 0x30000..=0x323AF
    )
}

fn grade_map() -> HashMap<&'static str, &'static str> {
    HashMap::from([
        (
            "onegrade1st",
            include_str!("../data/chaizi/onegrade1st.txt"),
        ),
        (
            "onegrade2nd",
            include_str!("../data/chaizi/onegrade2nd.txt"),
        ),
        (
            "twograde1st",
            include_str!("../data/chaizi/twograde1st.txt"),
        ),
        (
            "twograde2nd",
            include_str!("../data/chaizi/twograde2nd.txt"),
        ),
        (
            "threegrade1st",
            include_str!("../data/chaizi/threegrade1st.txt"),
        ),
        (
            "threegrade2nd",
            include_str!("../data/chaizi/threegrade2nd.txt"),
        ),
        (
            "fourgrade1st",
            include_str!("../data/chaizi/fourgrade1st.txt"),
        ),
        (
            "fourgrade2nd",
            include_str!("../data/chaizi/fourgrade2nd.txt"),
        ),
        (
            "fivegrade1st",
            include_str!("../data/chaizi/fivegrade1st.txt"),
        ),
        (
            "fivegrade2nd",
            include_str!("../data/chaizi/fivegrade2nd.txt"),
        ),
        (
            "sixgrade1st",
            include_str!("../data/chaizi/sixgrade1st.txt"),
        ),
        (
            "sixgrade2nd",
            include_str!("../data/chaizi/sixgrade2nd.txt"),
        ),
    ])
}

fn variant_map(sources: &[&str]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for source in sources {
        for line in source.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 2 {
                continue;
            }
            for target in &fields[1..] {
                add_variant(&mut map, fields[0], target);
                add_variant(&mut map, target, fields[0]);
            }
        }
    }
    map
}

fn add_variant(map: &mut HashMap<String, Vec<String>>, from: &str, to: &str) {
    let variants = map.entry(from.to_owned()).or_default();
    if !variants.iter().any(|value| value == to) {
        variants.push(to.to_owned());
    }
}

fn structure_map() -> HashMap<String, Structure> {
    let names = HashMap::from([
        ("⿰", "左右结构"),
        ("⿱", "上下结构"),
        ("⿲", "左中右结构"),
        ("⿳", "上中下结构"),
        ("⿴", "全包围结构"),
        ("⿵", "半包围结构"),
        ("⿶", "半包围结构"),
        ("⿷", "半包围结构"),
        ("⿸", "半包围结构"),
        ("⿹", "半包围结构"),
        ("⿺", "半包围结构"),
        ("⿻", "镶嵌结构"),
    ]);
    IDS_STRUCT
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.splitn(3, '\t').collect();
            (fields.len() == 3).then(|| {
                (
                    fields[0].to_owned(),
                    Structure {
                        name: names.get(fields[1]).unwrap_or(&"").to_string(),
                        parts: fields[2].split_whitespace().map(str::to_owned).collect(),
                    },
                )
            })
        })
        .collect()
}

// A character is expanded further only while it decomposes into characters;
// once its own decomposition contains a single-part entry (a stroke such as
// 一丨丿) the character itself is the component users type. `require_unpopular`
// additionally stops at components that two or more entries already use
// (王 stays 王 while the compound 弄 expands to 王+廾).
fn expands_further(part: &str, dictionary: &Dictionary, require_unpopular: bool) -> bool {
    let Some(&index) = dictionary.by_word.get(part) else {
        return false;
    };
    let parts = &dictionary.entries[index].parts;
    if parts.len() < 2 || parts.iter().any(|value| value == part) {
        return false;
    }
    if parts
        .iter()
        .any(|child| is_single_part_entry(child, dictionary))
    {
        return false;
    }
    if require_unpopular {
        let usage = dictionary
            .by_part
            .get(part)
            .map(|indexes| {
                indexes
                    .iter()
                    .map(|&index| dictionary.entries[index].word.as_str())
                    .collect::<HashSet<_>>()
                    .len()
            })
            .unwrap_or(0);
        if usage >= 2 {
            return false;
        }
    }
    true
}

fn is_single_part_entry(part: &str, dictionary: &Dictionary) -> bool {
    dictionary
        .by_word
        .get(part)
        .is_some_and(|&index| dictionary.entries[index].parts.len() == 1)
}

fn search_component_parts(
    part: &str,
    dictionary: &Dictionary,
    memo: &mut HashMap<String, Vec<String>>,
    depth: usize,
) -> Vec<String> {
    if let Some(parts) = memo.get(part) {
        return parts.clone();
    }
    let mut result = vec![part.to_owned()];
    let mut seen: HashSet<String> = result.iter().cloned().collect();
    if depth < 12 && expands_further(part, dictionary, false) {
        let index = dictionary.by_word[part];
        for child in dictionary.entries[index].parts.clone() {
            for piece in search_component_parts(&child, dictionary, memo, depth + 1) {
                if seen.insert(piece.clone()) {
                    result.push(piece);
                }
            }
        }
    }
    memo.insert(part.to_owned(), result.clone());
    result
}

fn leaf_component_parts(
    part: &str,
    dictionary: &Dictionary,
    memo: &mut HashMap<String, Vec<String>>,
    depth: usize,
) -> Vec<String> {
    if let Some(parts) = memo.get(part) {
        return parts.clone();
    }
    let result = if depth < 12 && expands_further(part, dictionary, true) {
        let index = dictionary.by_word[part];
        let mut expanded = Vec::new();
        for child in dictionary.entries[index].parts.clone() {
            expanded.extend(leaf_component_parts(&child, dictionary, memo, depth + 1));
        }
        expanded
    } else {
        vec![part.to_owned()]
    };
    memo.insert(part.to_owned(), result.clone());
    result
}

fn component_key(parts: &[String]) -> String {
    let mut sorted = parts.to_vec();
    sorted.sort_unstable();
    sorted.join(" ")
}

fn parse_codepoint(input: &str) -> Option<String> {
    let hex = input
        .strip_prefix("U+")
        .or_else(|| input.strip_prefix("u+"))?;
    (4..=6).contains(&hex.len()).then_some(())?;
    u32::from_str_radix(hex, 16)
        .ok()
        .and_then(char::from_u32)
        .map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_exact_and_simplified_component_matches() {
        let dictionary = Dictionary::load();
        let (exact, _) = dictionary.search("豐去皿");
        assert!(
            exact
                .iter()
                .any(|index| dictionary.entries[*index].word == "豔")
        );
        let (exact, _) = dictionary.search("豊去皿");
        assert!(
            exact
                .iter()
                .any(|index| dictionary.entries[*index].word == "豔")
        );
    }

    #[test]
    fn pinyin_table_covers_common_and_rare_chars() {
        let dictionary = Dictionary::load();
        assert_eq!(PINYIN_TABLE.len(), 46_151);
        assert_eq!(pinyin_of('洋'), "yáng");
        assert_eq!(pinyin_of('长'), "zhǎng");
        assert_eq!(pinyin_of('乐'), "lè");
        assert_eq!(dictionary.character_word("𧶐").pinyin, "lài");
        assert_eq!(dictionary.word_for_char("𧶐").pinyin, "lài");
        assert_eq!(dictionary.character_words("𧶐洋")[0].pinyin, "lài");
        for (ch, expected) in [
            ('㐂', "xǐ"),
            ('㴱', "shēn"),
            ('𤥜', "mò"),
            ('𥏼', "zhì"),
            ('𧪌', "jié"),
            ('𩓿', "rán"),
            ('𮶒', "xī"),
            ('凵', "qiǎn"),
            ('蛢', "píng"),
        ] {
            assert_eq!(pinyin_of(ch), expected, "table pinyin for {ch}");
            assert_eq!(dictionary.character_word(&ch.to_string()).pinyin, expected);
        }
        for ch in ['𮶒', '凵', '蛢'] {
            assert!(is_han(ch), "{ch} must not be filtered out of hanzi lookups");
        }
        assert!(!is_han('A'));
        assert!(!is_han('□'));
    }

    #[test]
    fn parses_valid_codepoints() {
        assert_eq!(parse_codepoint("U+263F6"), Some("𦏶".to_owned()));
        assert_eq!(parse_codepoint("U+D800"), None);
    }

    #[test]
    fn compound_parts_expand_so_leaf_queries_match() {
        let dictionary = Dictionary::load();
        let (exact, partial) = dictionary.search("⺮王廾");
        assert!(
            exact
                .iter()
                .chain(&partial)
                .any(|&index| dictionary.entries[index].word == "筭"),
            "筭 (竹+弄) must be reachable via leaf parts ⺮王廾"
        );
        let index = dictionary.by_word["筭"];
        assert_eq!(
            dictionary.entries[index].parts,
            vec!["竹".to_owned(), "弄".to_owned()]
        );
        let (exact, partial) = dictionary.search("木目心");
        assert!(
            exact
                .iter()
                .chain(&partial)
                .any(|&index| dictionary.entries[index].word == "想"),
            "想 (相+心) must be reachable via leaf parts 木目心"
        );
    }

    #[test]
    fn radical_block_characters_resolve_to_dictionary_components() {
        let dictionary = Dictionary::load();
        for parts in ["⺮王廾", "⺮", "⻔", "⻈", "⼀", "⻚"] {
            assert!(dictionary.supports(parts), "{parts} must be supported");
        }
        let (exact, partial) = dictionary.search("⺮");
        assert!(
            exact
                .iter()
                .chain(&partial)
                .any(|index| dictionary.entries[*index].parts.contains(&"竹".to_owned())),
            "⺮ must reach entries with a 竹 component"
        );
    }

    #[test]
    fn supports_dictionary_words_that_never_act_as_components() {
        let dictionary = Dictionary::load();
        assert!(dictionary.by_word.contains_key("搼"));
        assert!(!dictionary.by_part.contains_key("搼"));
        assert!(dictionary.supports("搼"));
        assert!(!dictionary.word_for_char("搼").parts.is_empty());
        assert!(!dictionary.supports("A"));
    }

    #[test]
    fn search_is_deterministic_with_duplicate_dictionary_rows() {
        let dictionary = Dictionary::load();
        let first = dictionary.search("拳");
        for _ in 0..16 {
            assert_eq!(dictionary.search("拳"), first);
        }
        let (_, partial) = first;
        let gen_index = partial
            .iter()
            .find(|index| dictionary.entries[**index].word == "搼")
            .expect("搼 in partial results");
        assert_eq!(
            dictionary.entries[*gen_index].parts,
            vec!["手".to_owned(), "拳".to_owned()]
        );
    }

    #[test]
    fn zuci_covers_common_chars_and_all_grade_lists() {
        let dictionary = Dictionary::load();
        assert!(
            ZUCI_TABLE.len() >= 5_000,
            "expected at least 5000 indexed characters, got {}",
            ZUCI_TABLE.len()
        );
        assert!(
            ZUCI_TABLE.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "ZUCI_TABLE must be strictly sorted by char"
        );
        assert_eq!(dictionary.phrases_for("善"), ["善良", "友善"]);
        assert_eq!(dictionary.phrases_for("𦏶"), ["", ""]);

        for &(ch, [first, second]) in ZUCI_TABLE {
            assert!(!first.is_empty(), "empty first phrase for {ch}");
            assert!(first.contains(ch), "phrase {first} missing {ch}");
            if !second.is_empty() {
                assert!(second.contains(ch), "phrase {second} missing {ch}");
                assert_ne!(first, second, "duplicate phrases for {ch}");
            }
        }

        for (grade, source) in &dictionary.grades {
            for ch in han_characters(source).chars() {
                let text = ch.to_string();
                let [first, second] = dictionary.phrases_for(&text);
                assert!(
                    !first.is_empty() && !second.is_empty(),
                    "grade {grade} char {ch} missing two phrases: [{first}, {second}]"
                );
            }
        }
    }
}
