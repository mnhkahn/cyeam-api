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
const MODEL_BRANDS_JSON: &str = include_str!("../data/model_brands.json");
include!(concat!(env!("OUT_DIR"), "/zuci_table.rs"));
include!(concat!(env!("OUT_DIR"), "/pinyin_table.rs"));
const MAX_INPUT_CHARS: usize = 8;
const MAX_LOOKUP_CHARS: usize = 204;
const MAX_RESULTS: usize = 100;
const MAX_VARIANTS: usize = 20;
const MAX_EXACT_COMBINATIONS: usize = 50_000;
const ASCII_UPLOAD_MAX_BYTES: usize = 4 * 1024 * 1024;
const ASCII_MAX_PIXELS: u64 = 4_000_000;
const ASCII_DEFAULT_COLUMNS: usize = 120;
const ASCII_MIN_COLUMNS: usize = 40;
const ASCII_MAX_COLUMNS: usize = 170;
const ASCII_GRAYS: &[u8] = b"@w#$kdtji. ";

#[derive(Clone, Debug)]
struct Entry {
    word: &'static str,
    parts: Box<[&'static str]>,
    extra_search_parts: Box<[&'static str]>,
    strokes_after_radical: u32,
}

impl Entry {
    fn has_search_part(&self, part: &str) -> bool {
        self.parts.contains(&part) || self.extra_search_parts.contains(&part)
    }
}

#[derive(Clone, Debug, Default)]
struct Structure {
    name: &'static str,
    parts: Box<[&'static str]>,
}

#[derive(Clone)]
enum IndexList {
    One(u32),
    Many(Box<[u32]>),
}

impl IndexList {
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::One(index) => std::slice::from_ref(index),
            Self::Many(indexes) => indexes,
        }
    }

    fn push(&mut self, value: u32) {
        let next = match self {
            Self::One(first) => vec![*first, value],
            Self::Many(existing) => {
                let mut vec = Vec::with_capacity(existing.len() + 1);
                vec.extend_from_slice(existing);
                vec.push(value);
                vec
            }
        };
        *self = Self::Many(next.into_boxed_slice());
    }
}

fn insert_exact(exact: &mut HashMap<Box<str>, IndexList>, key: Box<str>, index: u32) {
    exact
        .entry(key)
        .and_modify(|list| list.push(index))
        .or_insert(IndexList::One(index));
}

#[derive(Clone, Default)]
struct Dictionary {
    entries: Vec<Entry>,
    exact: HashMap<Box<str>, IndexList>,
    by_part: HashMap<&'static str, Box<[u32]>>,
    by_word: HashMap<&'static str, u32>,
    component_variants: HashMap<&'static str, Box<[&'static str]>>,
    char_variants: HashMap<&'static str, Box<[&'static str]>>,
    structures: HashMap<&'static str, Structure>,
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
        .route("/v1/ai/model-brands", get(model_brands))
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
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn health() -> &'static str {
    "ok"
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn model_brands_etag() -> String {
    format!("\"{:016x}\"", fnv1a_64(MODEL_BRANDS_JSON.as_bytes()))
}

async fn model_brands(headers: axum::http::HeaderMap) -> Response {
    let etag = model_brands_etag();
    let cache_control = HeaderValue::from_static("public, max-age=3600");
    let etag_header =
        HeaderValue::from_str(&etag).unwrap_or_else(|_| HeaderValue::from_static("\"v1\""));

    if let Some(if_none_match) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if if_none_match
            .split(',')
            .any(|tag| tag.trim() == etag || tag.trim().trim_start_matches("W/") == etag)
        {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, etag_header),
                    (header::CACHE_CONTROL, cache_control),
                ],
            )
                .into_response();
        }
    }

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (header::ETAG, etag_header),
            (header::CACHE_CONTROL, cache_control),
        ],
        MODEL_BRANDS_JSON,
    )
        .into_response()
}

fn metric_route(path: &str) -> &'static str {
    match path {
        "/healthz" => "/healthz",
        "/v1/zuzi" => "/v1/zuzi",
        "/v1/hanzi" => "/v1/hanzi",
        "/v1/pinyin" => "/v1/pinyin",
        "/v1/ai/model-brands" => "/v1/ai/model-brands",
        "/tool/asciiimg/exec" => "/tool/asciiimg/exec",
        p if p.starts_with("/v1/grades/") && !p["/v1/grades/".len()..].contains('/') => {
            "/v1/grades/{grade}"
        }
        _ => "unmatched",
    }
}

async fn observe_request(request: axum::extract::Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let route = metric_route(&path);
    let span = tracing::info_span!(
        "http.server.request",
        otel.kind = "server",
        http.request.method = %method,
        http.route = route,
        url.path = %path,
        http.response.status_code = tracing::field::Empty,
    );
    let started = std::time::Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status().as_u16();
    span.record("http.response.status_code", status);
    telemetry::record_request(&method, route, status, started.elapsed());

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
        let strokes: HashMap<&'static str, u32> = STROKES
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('|');
                let _codepoint = fields.next()?;
                let character = fields.next()?;
                let strokes = fields.next()?.parse().ok()?;
                Some((character, strokes))
            })
            .collect();

        let mut entries: Vec<Entry> = Vec::with_capacity(110_000);
        let mut exact: HashMap<Box<str>, IndexList> = HashMap::with_capacity(110_000);
        let mut by_part_builder: HashMap<&'static str, Vec<u32>> = HashMap::with_capacity(10_000);
        let mut by_word: HashMap<&'static str, u32> = HashMap::with_capacity(90_000);

        for line in RADICALS.lines() {
            let mut fields = line.split('\t');
            let Some(word) = fields.next().filter(|value| !value.is_empty()) else {
                continue;
            };
            let Some(parts_field) = fields.next() else {
                continue;
            };
            let parts: Vec<&'static str> = parts_field.split_whitespace().collect();
            if parts.is_empty() {
                continue;
            }
            let index = entries.len() as u32;
            let key = component_key(&parts).into_boxed_str();
            insert_exact(&mut exact, key, index);
            for (position, &part) in parts.iter().enumerate() {
                if !parts[..position].contains(&part) {
                    by_part_builder.entry(part).or_default().push(index);
                }
            }
            by_word.entry(word).or_insert(index);
            let strokes_after_radical = parts
                .iter()
                .skip(1)
                .filter_map(|part| strokes.get(part))
                .sum();
            entries.push(Entry {
                word,
                parts: parts.into_boxed_slice(),
                extra_search_parts: Box::new([]),
                strokes_after_radical,
            });
        }
        drop(strokes);

        // Decompositions are hierarchical (筭 = 竹+弄, 弄 = 王+廾), so a query
        // at one granularity must reach entries recorded at another. Expand
        // each part down to characters (expansion stops at any part whose own
        // decomposition contains a stroke like 一丨丿); the full union backs
        // partial matching, while the component-level leaves (which also stop
        // at widely used components like 王) back exact matching.
        let mut search_memo: HashMap<&'static str, Box<[&'static str]>> =
            HashMap::with_capacity(10_000);
        let mut leaf_memo: HashMap<&'static str, Box<[&'static str]>> =
            HashMap::with_capacity(10_000);
        let mut extra_buf: Vec<&'static str> = Vec::new();
        let mut leaf_buf: Vec<&'static str> = Vec::new();
        let mut key_buf = String::new();
        let mut sort_buf: Vec<&'static str> = Vec::new();

        for index in 0..entries.len() {
            extra_buf.clear();
            leaf_buf.clear();

            for part_pos in 0..entries[index].parts.len() {
                let part = entries[index].parts[part_pos];
                let expanded =
                    search_component_parts(part, &entries, &by_word, &mut search_memo, 0);
                for &piece in expanded {
                    if !entries[index].parts.contains(&piece) && !extra_buf.contains(&piece) {
                        extra_buf.push(piece);
                    }
                }
            }

            for part_pos in 0..entries[index].parts.len() {
                let part = entries[index].parts[part_pos];
                let leaves = leaf_component_parts(
                    part,
                    &entries,
                    &by_word,
                    &by_part_builder,
                    &mut leaf_memo,
                    0,
                );
                leaf_buf.extend_from_slice(leaves);
            }

            if leaf_buf.as_slice() != &*entries[index].parts {
                let parts_key = component_key(&entries[index].parts);
                component_key_into(&leaf_buf, &mut sort_buf, &mut key_buf);
                if key_buf != parts_key {
                    insert_exact(&mut exact, key_buf.as_str().into(), index as u32);
                }
            }

            for &part in &extra_buf {
                by_part_builder.entry(part).or_default().push(index as u32);
            }
            if !extra_buf.is_empty() {
                entries[index].extra_search_parts = extra_buf.as_slice().into();
            }
        }
        drop(search_memo);
        drop(leaf_memo);

        entries.shrink_to_fit();
        by_word.shrink_to_fit();
        exact.shrink_to_fit();
        let by_part = by_part_builder
            .into_iter()
            .map(|(key, values)| (key, values.into_boxed_slice()))
            .collect();

        Self {
            entries,
            exact,
            by_part,
            by_word,
            component_variants: variant_map(&[JP_VARIANTS, COMPONENT_VARIANTS, RADICAL_VARIANTS]),
            char_variants: variant_map(&[CHAR_VARIANTS]),
            structures: structure_map(),
            grades: grade_map(),
        }
    }

    fn supports(&self, parts: &str) -> bool {
        let mut buf = [0_u8; 4];
        parts.chars().all(|character| {
            let part = character.encode_utf8(&mut buf);
            // Single-character queries also serve "decompose this word" lookups,
            // so dictionary words that never act as a component must pass too.
            self.by_word.contains_key(part)
                || self.by_part.contains_key(part)
                || self
                    .component_candidates(part)
                    .iter()
                    .any(|&candidate| self.by_part.contains_key(candidate))
        })
    }

    fn component_candidates<'a>(&self, part: &'a str) -> Vec<&'a str> {
        let mut candidates = vec![part];
        for variants in [
            self.component_variants.get(part),
            self.char_variants.get(part),
        ] {
            if let Some(variants) = variants {
                for &value in variants.iter() {
                    if !candidates.contains(&value) {
                        candidates.push(value);
                    }
                }
            }
        }
        candidates
    }

    fn search(&self, parts: &str) -> (Vec<usize>, Vec<usize>) {
        let part_slices: Vec<&str> = parts
            .char_indices()
            .map(|(start, ch)| &parts[start..start + ch.len_utf8()])
            .collect();
        let candidates: Vec<Vec<&str>> = part_slices
            .iter()
            .map(|&part| self.component_candidates(part))
            .collect();
        let exact_candidates: Vec<Vec<&str>> = candidates
            .iter()
            .map(|choices| {
                choices
                    .iter()
                    .copied()
                    .filter(|&choice| self.by_part.contains_key(choice))
                    .collect()
            })
            .collect();

        let mut exact = Vec::new();
        let mut seen: HashSet<&'static str> = HashSet::new();
        if exact_candidates.iter().all(|choices| !choices.is_empty()) {
            let mut selected = Vec::with_capacity(exact_candidates.len());
            let mut sort_buf = Vec::with_capacity(exact_candidates.len());
            let mut key_buf = String::new();
            let mut remaining = MAX_EXACT_COMBINATIONS;
            self.exact_combinations(
                &exact_candidates,
                0,
                &mut selected,
                &mut sort_buf,
                &mut key_buf,
                &mut remaining,
                &mut seen,
                &mut exact,
            );
        }

        let mut smallest: Option<HashSet<usize>> = None;
        for choices in &candidates {
            let indexes: HashSet<usize> = choices
                .iter()
                .flat_map(|&candidate| {
                    self.by_part
                        .get(candidate)
                        .into_iter()
                        .flat_map(|list| list.iter().map(|&idx| idx as usize))
                })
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
            .filter(|&index| !seen.contains(self.entries[index].word))
            .filter(|&index| {
                let entry = &self.entries[index];
                candidates
                    .iter()
                    .all(|choices| choices.iter().any(|&choice| entry.has_search_part(choice)))
            })
            .collect();
        // Duplicate dictionary rows share a part count; break ties by load order
        // so the deduplication below always keeps the same entry.
        partial.sort_by_key(|&index| (self.entries[index].parts.len(), index));
        let mut partial_seen: HashSet<&'static str> = HashSet::new();
        partial.retain(|&index| partial_seen.insert(self.entries[index].word));
        partial.truncate(MAX_RESULTS);
        (exact, partial)
    }

    #[allow(clippy::too_many_arguments)]
    fn exact_combinations<'a>(
        &self,
        candidates: &[Vec<&'a str>],
        offset: usize,
        selected: &mut Vec<&'a str>,
        sort_buf: &mut Vec<&'a str>,
        key_buf: &mut String,
        remaining: &mut usize,
        seen: &mut HashSet<&'static str>,
        output: &mut Vec<usize>,
    ) {
        if output.len() >= MAX_RESULTS || *remaining == 0 {
            return;
        }
        if offset == candidates.len() {
            *remaining -= 1;
            component_key_into(selected, sort_buf, key_buf);
            if let Some(indexes) = self.exact.get(key_buf.as_str()) {
                for &index in indexes.as_slice() {
                    let index = index as usize;
                    if seen.insert(self.entries[index].word) {
                        output.push(index);
                        if output.len() >= MAX_RESULTS {
                            break;
                        }
                    }
                }
            }
            return;
        }
        for &candidate in &candidates[offset] {
            selected.push(candidate);
            self.exact_combinations(
                candidates,
                offset + 1,
                selected,
                sort_buf,
                key_buf,
                remaining,
                seen,
                output,
            );
            selected.pop();
            if output.len() >= MAX_RESULTS || *remaining == 0 {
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
            .map(|&index| self.word_from_entry(&self.entries[index as usize]))
            .unwrap_or_else(|| self.word_without_parts(word))
    }

    fn character_variants(&self, word: &str) -> Vec<Word> {
        self.char_variants
            .get(word)
            .into_iter()
            .flat_map(|variants| variants.iter().copied())
            .take(MAX_VARIANTS)
            .map(|variant| self.word_for_char(variant))
            .collect()
    }

    fn exact_variants(&self, exact: &[usize], partial: &[usize]) -> Vec<Word> {
        let mut seen: HashSet<&str> = exact
            .iter()
            .chain(partial)
            .map(|&index| self.entries[index].word)
            .collect();
        let mut results = Vec::new();
        for &index in exact {
            if let Some(variants) = self.char_variants.get(self.entries[index].word) {
                for &variant in variants.iter() {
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
        let mut word = self.word_without_parts(entry.word);
        word.parts = entry.parts.iter().map(|&part| part.to_owned()).collect();
        if let Some(structure) = self.structures.get(entry.word) {
            if *structure.parts != *entry.parts {
                word.structure = Some(structure.name.to_owned());
                word.simple_parts = structure
                    .parts
                    .iter()
                    .map(|&part| part.to_owned())
                    .collect();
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
        let Some(&index) = self.by_word.get(character) else {
            return CharacterWord {
                word: character.to_owned(),
                bushou: String::new(),
                exclude_bushou: String::new(),
                exclude_bushou_stroke: 0,
                pinyin,
                zuci: self.phrases_for(character),
            };
        };
        let entry = &self.entries[index as usize];
        CharacterWord {
            word: entry.word.to_owned(),
            bushou: entry.parts.first().copied().unwrap_or_default().to_owned(),
            exclude_bushou: entry.parts.get(1..).unwrap_or_default().join(" "),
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

fn variant_map(sources: &[&'static str]) -> HashMap<&'static str, Box<[&'static str]>> {
    let mut map: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
    for source in sources {
        for line in source.lines() {
            let fields: Vec<&'static str> = line.split_whitespace().collect();
            if fields.len() < 2 {
                continue;
            }
            for &target in &fields[1..] {
                add_variant(&mut map, fields[0], target);
                add_variant(&mut map, target, fields[0]);
            }
        }
    }
    map.into_iter()
        .map(|(key, values)| (key, values.into_boxed_slice()))
        .collect()
}

fn add_variant(
    map: &mut HashMap<&'static str, Vec<&'static str>>,
    from: &'static str,
    to: &'static str,
) {
    let variants = map.entry(from).or_default();
    if !variants.contains(&to) {
        variants.push(to);
    }
}

fn structure_map() -> HashMap<&'static str, Structure> {
    let mut map = HashMap::with_capacity(80_000);
    for line in IDS_STRUCT.lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(word), Some(marker), Some(parts_field)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let name = match marker {
            "⿰" => "左右结构",
            "⿱" => "上下结构",
            "⿲" => "左中右结构",
            "⿳" => "上中下结构",
            "⿴" => "全包围结构",
            "⿵" | "⿶" | "⿷" | "⿸" | "⿹" | "⿺" => "半包围结构",
            "⿻" => "镶嵌结构",
            _ => "",
        };
        let parts: Box<[&'static str]> = parts_field.split_whitespace().collect();
        map.insert(word, Structure { name, parts });
    }
    map.shrink_to_fit();
    map
}

// A character is expanded further only while it decomposes into characters;
// once its own decomposition contains a single-part entry (a stroke such as
// 一丨丿) the character itself is the component users type. `by_part` is only
// passed for leaf expansion, where we additionally stop at components that two
// or more entries already use (王 stays 王 while the compound 弄 expands to 王+廾).
fn expands_further(
    part: &str,
    entries: &[Entry],
    by_word: &HashMap<&'static str, u32>,
    by_part: Option<&HashMap<&'static str, Vec<u32>>>,
) -> bool {
    let Some(&index) = by_word.get(part) else {
        return false;
    };
    let parts = &entries[index as usize].parts;
    if parts.len() < 2 || parts.contains(&part) {
        return false;
    }
    if parts
        .iter()
        .any(|&child| is_single_part_entry(child, entries, by_word))
    {
        return false;
    }
    if let Some(by_part) = by_part {
        if let Some(indexes) = by_part.get(part) {
            if has_at_least_two_words(indexes, entries) {
                return false;
            }
        }
    }
    true
}

fn has_at_least_two_words(indexes: &[u32], entries: &[Entry]) -> bool {
    let mut first: Option<&'static str> = None;
    for &index in indexes {
        let word = entries[index as usize].word;
        match first {
            None => first = Some(word),
            Some(existing) if existing != word => return true,
            Some(_) => {}
        }
    }
    false
}

fn is_single_part_entry(
    part: &str,
    entries: &[Entry],
    by_word: &HashMap<&'static str, u32>,
) -> bool {
    by_word
        .get(part)
        .is_some_and(|&index| entries[index as usize].parts.len() == 1)
}

fn search_component_parts<'a>(
    part: &'static str,
    entries: &[Entry],
    by_word: &HashMap<&'static str, u32>,
    memo: &'a mut HashMap<&'static str, Box<[&'static str]>>,
    depth: usize,
) -> &'a [&'static str] {
    if !memo.contains_key(part) {
        let mut result = vec![part];
        if depth < 12 && expands_further(part, entries, by_word, None) {
            let index = by_word[part] as usize;
            for &child in entries[index].parts.iter() {
                let child_parts = search_component_parts(child, entries, by_word, memo, depth + 1);
                for &piece in child_parts {
                    if !result.contains(&piece) {
                        result.push(piece);
                    }
                }
            }
        }
        memo.insert(part, result.into_boxed_slice());
    }
    &memo[part]
}

fn leaf_component_parts<'a>(
    part: &'static str,
    entries: &[Entry],
    by_word: &HashMap<&'static str, u32>,
    by_part: &HashMap<&'static str, Vec<u32>>,
    memo: &'a mut HashMap<&'static str, Box<[&'static str]>>,
    depth: usize,
) -> &'a [&'static str] {
    if !memo.contains_key(part) {
        let result = if depth < 12 && expands_further(part, entries, by_word, Some(by_part)) {
            let index = by_word[part] as usize;
            let mut expanded = Vec::new();
            for &child in entries[index].parts.iter() {
                let child_leaves =
                    leaf_component_parts(child, entries, by_word, by_part, memo, depth + 1);
                expanded.extend_from_slice(child_leaves);
            }
            expanded.into_boxed_slice()
        } else {
            Box::new([part])
        };
        memo.insert(part, result);
    }
    &memo[part]
}

fn component_key(parts: &[&str]) -> String {
    let mut sort_buf = Vec::with_capacity(parts.len());
    let mut key_buf = String::new();
    component_key_into(parts, &mut sort_buf, &mut key_buf);
    key_buf
}

fn component_key_into<'a>(parts: &[&'a str], sort_buf: &mut Vec<&'a str>, out: &mut String) {
    sort_buf.clear();
    sort_buf.extend_from_slice(parts);
    sort_buf.sort_unstable();
    out.clear();
    for (idx, &part) in sort_buf.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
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
        let index = dictionary.by_word["筭"] as usize;
        assert_eq!(&*dictionary.entries[index].parts, &["竹", "弄"]);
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
                .any(|index| dictionary.entries[*index].parts.contains(&"竹")),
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
        assert_eq!(&*dictionary.entries[*gen_index].parts, &["手", "拳"]);
    }

    #[test]
    fn high_fanout_eight_char_query_finishes_promptly() {
        let dictionary = Dictionary::load();
        let started = std::time::Instant::now();
        let _ = dictionary.search("龍网長龜殺難終齒");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "high fan-out query took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn metric_route_normalizes_known_and_unknown_paths() {
        assert_eq!(metric_route("/healthz"), "/healthz");
        assert_eq!(metric_route("/v1/zuzi"), "/v1/zuzi");
        assert_eq!(metric_route("/v1/ai/model-brands"), "/v1/ai/model-brands");
        assert_eq!(metric_route("/v1/grades/onegrade1st"), "/v1/grades/{grade}");
        assert_eq!(metric_route("/v1/grades/a/b"), "unmatched");
        assert_eq!(metric_route("/swagger.json"), "unmatched");
        assert_eq!(metric_route("/.env"), "unmatched");
    }

    #[test]
    fn model_brands_json_is_valid_and_has_presets_and_brands() {
        #[derive(Deserialize)]
        struct RemotePreset {
            id: String,
            label: String,
            #[serde(rename = "baseUrl")]
            base_url: String,
            #[serde(rename = "defaultModel")]
            default_model: String,
        }
        #[derive(Deserialize)]
        struct BrandRule {
            id: String,
            label: String,
            color: String,
        }
        #[derive(Deserialize)]
        struct ModelBrandsDoc {
            version: u32,
            #[serde(rename = "refreshSeconds")]
            refresh_seconds: u64,
            #[serde(rename = "remotePresets")]
            remote_presets: Vec<RemotePreset>,
            brands: Vec<BrandRule>,
        }
        // Validate embedded JSON using axum's JSON extractor parser (serde_json via axum).
        let doc: ModelBrandsDoc =
            axum::Json::<ModelBrandsDoc>::from_bytes(MODEL_BRANDS_JSON.as_bytes())
                .expect("data/model_brands.json must be valid JSON")
                .0;
        assert!(doc.version >= 1);
        assert!(doc.refresh_seconds >= 300);
        assert!(doc.remote_presets.len() >= 4);
        assert!(doc.remote_presets.iter().all(|p| !p.id.is_empty()
            && !p.label.is_empty()
            && !p.base_url.is_empty()
            && !p.default_model.is_empty()));
        assert!(doc.brands.iter().any(|b| b.id == "openrouter"));
        assert!(doc.brands.iter().any(|b| b.id == "qwen"));
        assert!(
            doc.brands
                .iter()
                .all(|b| !b.id.is_empty() && !b.label.is_empty() && b.color.starts_with('#'))
        );
        assert!(model_brands_etag().starts_with('"'));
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
