//! Nhận diện trang web, liệt kê chương và lấy danh sách ảnh của từng chương.
//!
//! Hỗ trợ:
//!   - Trang dạng truyenggvn.com: /truyen-tranh/<tên>-<id>  (chương: <tên>-<id>-chap-N.html)
//!   - mangapill.com: /manga/<id>/<tên>  (chương: /chapters/<id>-<mã>/<tên>-chapter-N)
//!   - manhuagui.com: /comic/<id>/  (chương: /comic/<id>/<mã>.html)
//!   - mycomic.com: /comics/<id>  (chương: /chapters/<mã>)
//!   - Trang Blogger (vd. pokemonspecial.com): liệt kê bài viết qua feed JSON của Blogger
//!
//! Từ chối:
//!   - cuutruyen.net (ảnh bị xáo trộn bằng DRM)

use crate::i18n::t;
use crate::tf;
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::{StatusCode, Url};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::thread::sleep;
use std::time::Duration;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/130.0 Safari/537.36";

#[derive(Clone, Debug)]
pub enum Kind {
    Blogger,
    Truyenggvn { sid: String },
    Mangapill,
    Manhuagui,
    Mycomic,
}

impl Kind {
    /// Giới hạn số ảnh tải cùng lúc với trang hay chặn IP tải nhanh.
    pub fn max_workers(&self) -> usize {
        match self {
            Kind::Manhuagui | Kind::Mycomic => 2,
            _ => usize::MAX,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Chapter {
    /// Tên hiển thị, vd. "Chương 1.1" hoặc tiêu đề bài Blogger
    pub title: String,
    pub url: String,
    /// Nhóm (nhãn Blogger), có thể rỗng
    pub group: String,
    /// Số chương dạng "0001" / "0001.1" (rỗng nếu trang không có số chương)
    pub number: String,
}

#[derive(Clone, Debug)]
pub struct Series {
    pub title: String,
    pub site: String,
    pub kind: Kind,
    pub referer: String,
    pub chapters: Vec<Chapter>,
}

pub fn client() -> Client {
    Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .expect("không tạo được HTTP client")
}

pub enum GetErr {
    NotFound,
    Other(String),
}

impl From<GetErr> for String {
    fn from(e: GetErr) -> String {
        match e {
            GetErr::NotFound => t("không tồn tại (404)", "not found (404)").into(),
            GetErr::Other(s) => s,
        }
    }
}

/// GET có thử lại (2s, 4s, 8s). 404 trả về ngay.
pub fn get_bytes(http: &Client, url: &str, referer: Option<&str>) -> Result<Vec<u8>, GetErr> {
    let mut last = String::new();
    for attempt in 0..4 {
        if attempt > 0 {
            sleep(Duration::from_secs(1 << attempt));
        }
        let mut req = http.get(url);
        if let Some(r) = referer {
            req = req.header("Referer", r);
        }
        match req.send() {
            Ok(resp) if resp.status() == StatusCode::NOT_FOUND => return Err(GetErr::NotFound),
            Ok(resp) if resp.status().is_success() => match resp.bytes() {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => last = tf!("lỗi đọc dữ liệu: {e}", "read error: {e}"),
            },
            // Cloudflare chặn hoặc bắt xác minh trình duyệt: thử lại cũng vô ích, phần mềm không vượt lớp này
            Ok(resp)
                if resp.status() == StatusCode::FORBIDDEN
                    && resp.headers().get("server").is_some_and(|v| v == "cloudflare") =>
            {
                return Err(GetErr::Other(
                    t(
                        "trang web dùng Cloudflare và đang chặn phần mềm tải tự động (403)",
                        "the site uses Cloudflare and is blocking automated downloads (403)",
                    )
                    .into(),
                ));
            }
            Ok(resp) => last = format!("HTTP {}", resp.status()),
            Err(e) => last = tf!("lỗi kết nối: {e}", "connection error: {e}"),
        }
    }
    Err(GetErr::Other(format!("{last} ({url})")))
}

pub fn get_text(http: &Client, url: &str, referer: Option<&str>) -> Result<String, GetErr> {
    get_bytes(http, url, referer).map(|b| String::from_utf8_lossy(&b).into_owned())
}

// ------------------------------------------------------------------ nhận diện

static TRUYENGGVN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<series>/truyen-tranh/[^/]+?-(?P<sid>\d+))(?:-chap-[^/]+?)?(?:\.html)?/?$").unwrap()
});

static MANGAPILL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/(?:manga/(\d+)(?:/[^/]*)?|chapters/(\d+)-\d+(?:/[^/]*)?)/?$").unwrap());

static MANHUAGUI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/comic/(\d+)(?:/(?:\d+\.html)?)?$").unwrap());

static MYCOMIC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(/cn)?/comics/(\d+)/?$").unwrap());

/// Kiểm tra URL: trả về thông tin truyện + danh sách chương, hoặc lý do không tải được.
pub fn inspect(http: &Client, input: &str) -> Result<Series, String> {
    let input = input.trim();
    let url = Url::parse(input)
        .or_else(|_| Url::parse(&format!("https://{input}")))
        .map_err(|_| {
            t(
                "Địa chỉ không hợp lệ. Hãy dán đầy đủ, vd. https://truyenggvn.com/truyen-tranh/...",
                "Invalid address. Paste the full link, e.g. https://truyenggvn.com/truyen-tranh/...",
            )
            .to_string()
        })?;
    let host = url.host_str().unwrap_or("").to_lowercase();

    if host.contains("cuutruyen") {
        return Err(t(
            "Không hỗ trợ cuutruyen.net: ảnh trên trang này bị xáo trộn bằng cơ chế bảo vệ bản quyền \
             (DRM), phần mềm không giải mã lớp bảo vệ này.",
            "cuutruyen.net is not supported: its images are scrambled with copy protection (DRM), \
             which this software does not decode.",
        )
        .into());
    }

    if let Some(c) = TRUYENGGVN_RE.captures(url.path()) {
        let origin = origin(&url);
        let series_url = format!("{origin}{}", &c["series"]);
        return inspect_truyenggvn(http, &origin, &series_url, &c["sid"]);
    }

    if matches!(host.as_str(), "mangapill.com" | "www.mangapill.com") {
        let Some(c) = MANGAPILL_RE.captures(url.path()) else {
            return Err(t(
                "Hãy dán link trang truyện hoặc link một chương, vd. https://mangapill.com/manga/<số>/<tên>",
                "Paste a comic page or chapter link, e.g. https://mangapill.com/manga/<number>/<name>",
            )
            .into());
        };
        let id = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
        return inspect_mangapill(http, &origin(&url), id);
    }

    if host == "manhuagui.com" || host.ends_with(".manhuagui.com") {
        let Some(c) = MANHUAGUI_RE.captures(url.path()) else {
            return Err(t(
                "Hãy dán link trang truyện hoặc link một chương, vd. https://tw.manhuagui.com/comic/<số>/",
                "Paste a comic page or chapter link, e.g. https://tw.manhuagui.com/comic/<number>/",
            )
            .into());
        };
        // bản di động (m.) có cấu trúc khác nên dùng bản thường
        let sub = if host.starts_with("tw.") { "tw" } else { "www" };
        return inspect_manhuagui(http, &format!("https://{sub}.manhuagui.com"), &c[1]);
    }

    if matches!(host.as_str(), "mycomic.com" | "www.mycomic.com") {
        let Some(c) = MYCOMIC_RE.captures(url.path()) else {
            return Err(t(
                "Hãy dán link trang truyện, vd. https://mycomic.com/comics/<số>",
                "Paste a comic page link, e.g. https://mycomic.com/comics/<number>",
            )
            .into());
        };
        let lang = c.get(1).map_or("", |m| m.as_str());
        return inspect_mycomic(http, lang, &c[2]);
    }

    match inspect_blogger(http, &url) {
        Ok(s) => Ok(s),
        Err(BloggerErr::NotBlogger) => Err(tf!(
            "Chưa hỗ trợ trang {host}.\nHiện hỗ trợ: các trang dạng truyenggvn.com (/truyen-tranh/...), mangapill.com, \
             manhuagui.com, mycomic.com và các trang chạy trên Blogger (vd. pokemonspecial.com).",
            "{host} is not supported yet.\nSupported: sites like truyenggvn.com (/truyen-tranh/...), mangapill.com, \
             manhuagui.com, mycomic.com and sites running on Blogger (e.g. pokemonspecial.com)."
        )),
        Err(BloggerErr::Failed(e)) => Err(e),
    }
}

fn origin(url: &Url) -> String {
    let mut s = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
    if let Some(p) = url.port() {
        s.push_str(&format!(":{p}"));
    }
    s
}

// ------------------------------------------------------------------ truyenggvn

/// "1" -> (1,0); "1-2" -> (1,2); "12-fix" -> (12,0)
fn chap_key(slug: &str) -> (u64, u64) {
    let mut parts = slug.split(['-', '.']);
    let a = parts.next().and_then(|p| p.parse().ok()).unwrap_or(u64::MAX);
    let b = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (a, b)
}

fn get_series_page(http: &Client, origin: &str, series_url: &str) -> Result<String, String> {
    get_text(http, series_url, Some(&format!("{origin}/"))).map_err(|e| match e {
        GetErr::NotFound => {
            t("Trang truyện không tồn tại (404). Kiểm tra lại địa chỉ.", "Comic page not found (404). Check the address.")
                .to_string()
        }
        GetErr::Other(s) => tf!("Không mở được trang truyện: {s}", "Could not open the comic page: {s}"),
    })
}

fn no_chapters() -> String {
    t(
        "Mở được trang nhưng không tìm thấy danh sách chương (có thể trang đã đổi cấu trúc).",
        "The page opened but no chapter list was found (the site may have changed its layout).",
    )
    .into()
}

fn inspect_truyenggvn(http: &Client, origin: &str, series_url: &str, sid: &str) -> Result<Series, String> {
    let html = get_series_page(http, origin, series_url)?;
    let doc = Html::parse_document(&html);

    let path = Url::parse(series_url).map(|u| u.path().to_string()).unwrap_or_default();
    let link_re = Regex::new(&format!(r"{}-chap-([0-9][0-9A-Za-z-]*)\.html", regex::escape(&path))).unwrap();
    let mut slugs: BTreeMap<(u64, u64), (String, String)> = BTreeMap::new();
    let a_sel = Selector::parse("a[href]").unwrap();
    for a in doc.select(&a_sel) {
        let href = a.value().attr("href").unwrap_or("");
        if let Some(m) = link_re.captures(href) {
            let slug = m[1].to_string();
            let full = Url::parse(series_url)
                .and_then(|b| b.join(href))
                .map(|u| u.to_string())
                .unwrap_or_else(|_| href.to_string());
            slugs.entry(chap_key(&slug)).or_insert((slug, full));
        }
    }
    if slugs.is_empty() {
        return Err(no_chapters());
    }

    let title = first_text(&doc, "h1")
        .or_else(|| meta(&doc, "og:title"))
        .unwrap_or_else(|| "Truyện".into());

    let chapters = slugs
        .into_iter()
        .map(|((a, b), (_slug, url))| {
            let (number, title) = if b > 0 {
                (format!("{a:04}.{b}"), format!("Chương {a}.{b}"))
            } else if a == u64::MAX {
                (String::new(), format!("Chương {_slug}"))
            } else {
                (format!("{a:04}"), format!("Chương {a}"))
            };
            Chapter { title, url, group: String::new(), number }
        })
        .collect();

    Ok(Series {
        title,
        site: Url::parse(origin).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default(),
        kind: Kind::Truyenggvn { sid: sid.to_string() },
        referer: format!("{origin}/"),
        chapters,
    })
}

const LAZY_ATTRS: [&str; 5] = ["data-src", "data-original", "data-lazy-src", "data-url", "src"];

fn truyenggvn_images(html: &str, page_url: &str, sid: &str, slug: &str) -> Vec<String> {
    let doc = Html::parse_document(html);
    let img_sel = Selector::parse("img").unwrap();
    let base = Url::parse(page_url).ok();
    let strict = Regex::new(&format!(r"/{sid}/{}/(\d+)\.[A-Za-z0-9]+(?:\?|$)", regex::escape(slug))).unwrap();
    let loose = Regex::new(&format!(r"/{sid}/[^/]+/(\d+)\.[A-Za-z0-9]+(?:\?|$)")).unwrap();

    for pat in [&strict, &loose] {
        let mut found: BTreeMap<u64, String> = BTreeMap::new();
        for img in doc.select(&img_sel) {
            for attr in LAZY_ATTRS {
                let v = img.value().attr(attr).unwrap_or("").trim();
                if v.is_empty() {
                    continue;
                }
                if let Some(m) = pat.captures(v) {
                    let n: u64 = m[1].parse().unwrap_or(0);
                    let full = base.as_ref().and_then(|b| b.join(v).ok()).map(|u| u.to_string()).unwrap_or(v.into());
                    found.entry(n).or_insert(full);
                    break;
                }
            }
        }
        if !found.is_empty() {
            return found.into_values().collect();
        }
    }

    // dự phòng: ảnh nằm trong script/JSON
    let text = html.replace("\\/", "/");
    let re = Regex::new(&format!(
        r#"https?:[^"'\s<>]*?/{sid}/{}/(\d+)\.[A-Za-z0-9]+(?:\?[^"'\s<>]*)?"#,
        regex::escape(slug)
    ))
    .unwrap();
    let mut found: BTreeMap<u64, String> = BTreeMap::new();
    for m in re.captures_iter(&text) {
        found.entry(m[1].parse().unwrap_or(0)).or_insert(m[0].to_string());
    }
    found.into_values().collect()
}

// ------------------------------------------------------------------ mangapill

fn inspect_mangapill(http: &Client, origin: &str, id: &str) -> Result<Series, String> {
    // trang tự chuyển hướng /manga/<id> sang địa chỉ đầy đủ có tên truyện
    let html = get_series_page(http, origin, &format!("{origin}/manga/{id}"))?;
    let doc = Html::parse_document(&html);
    let chapters = mangapill_chapters(&doc, origin, id);
    if chapters.is_empty() {
        return Err(no_chapters());
    }
    Ok(Series {
        title: first_text(&doc, "h1").or_else(|| meta(&doc, "og:title")).unwrap_or_else(|| "Truyện".into()),
        site: "mangapill.com".into(),
        kind: Kind::Mangapill,
        referer: format!("{origin}/"),
        chapters,
    })
}

/// Danh sách chương, từ cũ đến mới. Mã trong link (vd. 10090100 = chương 90.1) tăng dần theo số chương.
fn mangapill_chapters(doc: &Html, origin: &str, id: &str) -> Vec<Chapter> {
    let link_re = Regex::new(&format!(r"^(?:https?://[^/]+)?(/chapters/{id}-(\d+)(?:/.*)?)$")).unwrap();
    let num_re = Regex::new(r"^Chapter (\d+)(\.\d+)?$").unwrap();
    let a_sel = Selector::parse("a[href]").unwrap();
    let mut links: BTreeMap<u64, (String, String)> = BTreeMap::new();
    for a in doc.select(&a_sel) {
        let Some(m) = link_re.captures(a.value().attr("href").unwrap_or("")) else { continue };
        let Ok(code) = m[2].parse() else { continue };
        let text = a.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
        links.entry(code).or_insert((text, format!("{origin}{}", &m[1])));
    }

    let mut seen = HashSet::new();
    links
        .into_iter()
        .map(|(code, (text, url))| {
            let (mut number, mut title) = match num_re.captures(&text) {
                Some(c) => {
                    let n: u64 = c[1].parse().unwrap_or(0);
                    let frac = c.get(2).map_or("", |f| f.as_str());
                    (format!("{n:04}{frac}"), format!("Chương {n}{frac}"))
                }
                None if text.is_empty() => (String::new(), format!("Chương {code}")),
                None => (String::new(), text),
            };
            // trùng tên thì thêm mã, nếu không file sau sẽ bị coi là đã có và bỏ qua
            if !seen.insert(title.clone()) {
                title = format!("{title} ({code})");
                number.clear();
            }
            Chapter { title, url, group: String::new(), number }
        })
        .collect()
}

/// Ảnh khớp `selector`, theo thứ tự trong trang (ưu tiên data-src)
fn selected_images(html: &str, page_url: &str, selector: &str) -> Vec<String> {
    let doc = Html::parse_document(html);
    let base = Url::parse(page_url).ok();
    doc.select(&Selector::parse(selector).unwrap())
        .filter_map(|img| img.value().attr("data-src").or_else(|| img.value().attr("src")))
        .filter_map(|src| base.as_ref()?.join(src.trim()).ok())
        .map(|u| u.to_string())
        .collect()
}

// ------------------------------------------------------------------ manhuagui

fn inspect_manhuagui(http: &Client, origin: &str, id: &str) -> Result<Series, String> {
    let html = get_series_page(http, origin, &format!("{origin}/comic/{id}/"))?;
    let doc = Html::parse_document(&html);
    let chapters = manhuagui_chapters(&doc, origin, id);
    if chapters.is_empty() {
        // truyện 18+: trang giấu danh sách chương cho tới khi người đọc xác nhận tuổi
        if doc.select(&Selector::parse("#checkAdult, #__VIEWSTATE").unwrap()).next().is_some() {
            return Err(t(
                "Truyện này yêu cầu xác nhận đủ 18 tuổi trên trang web nên phần mềm không tải được.",
                "This comic requires age confirmation on the website, so it cannot be downloaded.",
            )
            .into());
        }
        return Err(no_chapters());
    }
    Ok(Series {
        title: first_text(&doc, "h1").or_else(|| meta(&doc, "og:title")).unwrap_or_else(|| "Truyện".into()),
        site: Url::parse(origin).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default(),
        kind: Kind::Manhuagui,
        referer: format!("{origin}/"),
        chapters,
    })
}

/// Trang chia chương thành mục (<h4>: 單話, 單行本, 番外篇...). Mỗi mục có một hoặc nhiều <ul> xếp từ cũ
/// đến mới, nhưng chương trong từng <ul> lại xếp từ mới đến cũ.
fn manhuagui_chapters(doc: &Html, origin: &str, id: &str) -> Vec<Chapter> {
    let link_re = Regex::new(&format!(r"/comic/{id}/(\d+)\.html$")).unwrap();
    let a_sel = Selector::parse("li > a[href]").unwrap();
    let mut group = String::new();
    let (mut ids, mut titles) = (HashSet::new(), HashSet::new());
    let mut out = Vec::new();
    for el in doc.select(&Selector::parse("h4, [id^=chapter-list-] ul").unwrap()) {
        if el.value().name() == "h4" {
            group = el.text().collect::<String>().trim().to_string();
            continue;
        }
        for a in el.select(&a_sel).collect::<Vec<_>>().into_iter().rev() {
            let Some(m) = link_re.captures(a.value().attr("href").unwrap_or("")) else { continue };
            let cid = m[1].to_string();
            if !ids.insert(cid.clone()) {
                continue;
            }
            let mut title = a.value().attr("title").unwrap_or("").trim().to_string();
            if title.is_empty() {
                title = a.text().collect::<String>().trim().to_string();
            }
            // trùng tên thì thêm mã, nếu không file sau sẽ bị coi là đã có và bỏ qua
            if title.is_empty() || !titles.insert(title.clone()) {
                title = format!("{title} ({cid})").trim().to_string();
            }
            out.push(Chapter {
                title,
                url: format!("{origin}/comic/{id}/{cid}.html"),
                group: group.clone(),
                number: String::new(),
            });
        }
    }
    out
}

/// Danh sách ảnh nằm trong script nén: }('<mã>',<cơ số>,<số từ>,'<bảng từ nén LZString>'...
static PACKED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\}\('((?:[^'\\]|\\.)*)',(\d+),\d+,'([A-Za-z0-9+/=]+)'").unwrap());
static ESCAPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(.)").unwrap());
static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9A-Za-z_]+").unwrap());

/// Giải mã số thứ tự từ: 0-9, a-z, A-Z
fn packed_index(word: &str, radix: usize) -> Option<usize> {
    word.bytes().try_fold(0usize, |n, b| {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'z' => b - b'a' + 10,
            b'A'..=b'Z' => b - b'A' + 36,
            _ => return None,
        } as usize;
        if d >= radix { None } else { n.checked_mul(radix)?.checked_add(d) }
    })
}

fn manhuagui_images(html: &str) -> Vec<String> {
    manhuagui_data(html).unwrap_or_default()
}

fn manhuagui_data(html: &str) -> Option<Vec<String>> {
    let m = PACKED_RE.captures(html)?;
    let radix: usize = m[2].parse().ok()?;
    let dict = String::from_utf16(&lz_str::decompress_from_base64(&m[3])?).ok()?;
    let dict: Vec<&str> = dict.split('|').collect();
    let code = ESCAPE_RE.replace_all(&m[1], "$1");
    let code = WORD_RE.replace_all(&code, |w: &regex::Captures| {
        let word = packed_index(&w[0], radix).and_then(|i| dict.get(i)).filter(|s| !s.is_empty());
        word.map_or_else(|| w[0].to_string(), |s| s.to_string())
    });
    let v: Value = serde_json::from_str(code.get(code.find('{')?..=code.rfind('}')?)?).ok()?;

    let path = v["path"].as_str()?;
    let text = |x: &Value| x.as_str().map_or_else(|| x.to_string(), String::from);
    v["files"]
        .as_array()?
        .iter()
        .map(|f| {
            let mut u = Url::parse(&format!("https://i.hamreus.com{path}{}", f.as_str()?)).ok()?;
            if v["sl"].is_object() {
                u.query_pairs_mut().append_pair("e", &text(&v["sl"]["e"])).append_pair("m", &text(&v["sl"]["m"]));
            }
            Some(u.to_string())
        })
        .collect()
}

// ------------------------------------------------------------------ mycomic

fn inspect_mycomic(http: &Client, lang: &str, id: &str) -> Result<Series, String> {
    let origin = "https://mycomic.com";
    let html = get_series_page(http, origin, &format!("{origin}{lang}/comics/{id}"))?;
    let doc = Html::parse_document(&html);
    let chapters = mycomic_chapters(&doc, &format!("{origin}{lang}"));
    if chapters.is_empty() {
        return Err(no_chapters());
    }
    Ok(Series {
        title: first_text(&doc, "div[data-flux-card] div[data-flux-heading]")
            .or_else(|| meta(&doc, "og:title"))
            .unwrap_or_else(|| "Truyện".into()),
        site: "mycomic.com".into(),
        kind: Kind::Mycomic,
        referer: format!("{origin}/"),
        chapters,
    })
}

/// Mỗi nhóm chương là một khối có x-data="{ ... chapters: [{"id":1,"title":"..."}, ...] }", xếp từ mới đến cũ.
fn mycomic_chapters(doc: &Html, base: &str) -> Vec<Chapter> {
    let name_sel = Selector::parse("div > div:first-child > div:first-child").unwrap();
    let (mut ids, mut titles) = (HashSet::new(), HashSet::new());
    let mut out = Vec::new();
    for el in doc.select(&Selector::parse("[x-data]").unwrap()) {
        let data = el.value().attr("x-data").unwrap_or("");
        let Some((_, list)) = data.split_once("chapters: ") else { continue };
        // chỉ đọc giá trị JSON đầu tiên, phần mã phía sau bỏ qua
        let Some(Ok(Value::Array(list))) = serde_json::Deserializer::from_str(list).into_iter::<Value>().next() else {
            continue;
        };
        let group = el
            .select(&name_sel)
            .next()
            .map(|e| e.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        for c in list.iter().rev() {
            let Some(cid) = c["id"].as_u64() else { continue };
            if !ids.insert(cid) {
                continue;
            }
            let mut title = c["title"].as_str().unwrap_or("").trim().to_string();
            // trùng tên thì thêm mã, nếu không file sau sẽ bị coi là đã có và bỏ qua
            if title.is_empty() || !titles.insert(title.clone()) {
                title = format!("{title} ({cid})").trim().to_string();
            }
            out.push(Chapter { title, url: format!("{base}/chapters/{cid}"), group: group.clone(), number: String::new() });
        }
    }
    out
}

// ------------------------------------------------------------------ Blogger

enum BloggerErr {
    NotBlogger,
    Failed(String),
}

struct Post {
    title: String,
    url: String,
    published: String,
    labels: Vec<String>,
}

fn feed_url(origin: &str, label: Option<&str>) -> Url {
    let mut u = Url::parse(origin).unwrap();
    {
        let mut seg = u.path_segments_mut().unwrap();
        seg.clear().extend(["feeds", "posts", "summary"]);
        if let Some(l) = label {
            seg.extend(["-", l]);
        }
    }
    u
}

fn feed_json(http: &Client, mut u: Url, start: usize, max: usize) -> Result<Value, GetErr> {
    u.query_pairs_mut()
        .append_pair("alt", "json")
        .append_pair("max-results", &max.to_string())
        .append_pair("start-index", &start.to_string())
        .append_pair("orderby", "published");
    let body = get_text(http, u.as_str(), None)?;
    serde_json::from_str(&body).map_err(|_| GetErr::Other("feed: not JSON".into()))
}

fn feed_total(v: &Value) -> usize {
    v["feed"]["openSearch$totalResults"]["$t"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn fetch_feed(http: &Client, origin: &str, label: Option<&str>) -> Result<Vec<Post>, String> {
    let mut posts = Vec::new();
    let mut start = 1;
    loop {
        let v = feed_json(http, feed_url(origin, label), start, 150).map_err(String::from)?;
        let entries = v["feed"]["entry"].as_array().cloned().unwrap_or_default();
        for e in &entries {
            let Some(link) = e["link"].as_array().and_then(|ls| {
                ls.iter().find(|l| l["rel"] == "alternate").and_then(|l| l["href"].as_str())
            }) else {
                continue;
            };
            posts.push(Post {
                title: e["title"]["$t"].as_str().unwrap_or("").trim().to_string(),
                url: link.to_string(),
                published: e["published"]["$t"].as_str().unwrap_or("").to_string(),
                labels: e["category"]
                    .as_array()
                    .map(|cs| cs.iter().filter_map(|c| c["term"].as_str().map(String::from)).collect())
                    .unwrap_or_default(),
            });
        }
        start += entries.len(); // Blogger có thể trả ít hơn số yêu cầu mỗi trang
        if entries.is_empty() || start > feed_total(&v) {
            break;
        }
        sleep(Duration::from_millis(300));
    }
    Ok(posts)
}

fn inspect_blogger(http: &Client, url: &Url) -> Result<Series, BloggerErr> {
    let origin = origin(url);
    let head = match feed_json(http, feed_url(&origin, None), 1, 0) {
        Ok(v) if v["feed"].is_object() => v,
        Ok(_) | Err(GetErr::NotFound) => return Err(BloggerErr::NotBlogger),
        Err(GetErr::Other(e)) if e.contains("JSON") => return Err(BloggerErr::NotBlogger),
        Err(GetErr::Other(e)) => return Err(BloggerErr::Failed(tf!("Không kết nối được: {e}", "Could not connect: {e}"))),
    };
    let blog_title = head["feed"]["title"]["$t"].as_str().unwrap_or("Truyện").trim().to_string();
    let total = feed_total(&head);

    // URL dạng /search/label/<nhãn> -> chỉ lấy nhãn đó
    let label_in_url = {
        let segs: Vec<String> = url
            .path_segments()
            .map(|s| s.map(urlencoding_decode).collect())
            .unwrap_or_default();
        segs.windows(3).find(|w| w[0] == "search" && w[1] == "label").map(|w| w[2].clone())
    };

    let fail = |e: String| BloggerErr::Failed(tf!("Lỗi khi đọc danh sách bài: {e}", "Error reading the post list: {e}"));
    let mut seen: HashMap<String, Post> = HashMap::new();
    if let Some(l) = &label_in_url {
        for p in fetch_feed(http, &origin, Some(l)).map_err(fail)? {
            seen.entry(p.url.clone()).or_insert(p);
        }
    } else {
        // gộp feed theo từng nhãn (ít bị cắt), rồi bổ sung bằng feed chung
        let labels: Vec<String> = head["feed"]["category"]
            .as_array()
            .map(|cs| cs.iter().filter_map(|c| c["term"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        for l in &labels {
            for p in fetch_feed(http, &origin, Some(l)).map_err(fail)? {
                seen.entry(p.url.clone()).or_insert(p);
            }
        }
        if seen.len() < total {
            for p in fetch_feed(http, &origin, None).map_err(fail)? {
                seen.entry(p.url.clone()).or_insert(p);
            }
        }
    }
    if seen.is_empty() {
        return Err(BloggerErr::Failed(t("Trang Blogger này không có bài viết nào.", "This Blogger site has no posts.").into()));
    }

    let mut posts: Vec<Post> = seen.into_values().collect();
    posts.sort_by(|a, b| a.published.cmp(&b.published).then(a.url.cmp(&b.url)));
    let chapters = posts
        .into_iter()
        .map(|p| Chapter {
            title: if p.title.is_empty() { p.url.clone() } else { p.title },
            url: p.url,
            group: p.labels.first().cloned().unwrap_or_default(),
            number: String::new(),
        })
        .collect();

    Ok(Series {
        title: label_in_url.map(|l| format!("{blog_title} - {l}")).unwrap_or(blog_title),
        site: url.host_str().unwrap_or("").to_string(),
        kind: Kind::Blogger,
        referer: format!("{origin}/"),
        chapters,
    })
}

fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(v) = s.get(i + 1..i + 3).ok_or(()).and_then(|h| u8::from_str_radix(h, 16).map_err(|_| ())) {
                out.push(v);
                i += 3;
                continue;
            }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const NAV_ALTS: [&str; 4] = ["chương cũ hơn", "chương mới hơn", "trang chủ", "back to top"];

fn is_blogger_img(u: &str) -> bool {
    u.contains("googleusercontent.com") || u.contains("bp.blogspot.com")
}

static BLOGGER_SIZE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/s\d+(-[a-z]+)?/").unwrap());

fn blogger_images(html: &str, page_url: &str) -> Vec<String> {
    let doc = Html::parse_document(html);
    let base = Url::parse(page_url).ok();
    let body = [".post-body", ".entry-content", "article"]
        .iter()
        .find_map(|s| doc.select(&Selector::parse(s).unwrap()).next());
    let img_sel = Selector::parse("img").unwrap();
    let imgs: Vec<ElementRef> = match body {
        Some(b) => b.select(&img_sel).collect(),
        None => doc.select(&img_sel).collect(),
    };

    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for img in imgs {
        let alt = img.value().attr("alt").unwrap_or("").trim().to_lowercase();
        if NAV_ALTS.contains(&alt.as_str()) {
            continue;
        }
        let parent_href = img
            .parent()
            .and_then(ElementRef::wrap)
            .filter(|p| p.value().name() == "a")
            .and_then(|p| p.value().attr("href"))
            .filter(|h| is_blogger_img(h));
        let src = parent_href
            .or_else(|| img.value().attr("src"))
            .or_else(|| img.value().attr("data-src"))
            .unwrap_or("");
        if src.is_empty() || !is_blogger_img(src) {
            continue;
        }
        let full = base.as_ref().and_then(|b| b.join(src).ok()).map(|u| u.to_string()).unwrap_or(src.into());
        let full = BLOGGER_SIZE_RE.replace(&full, "/s0/").into_owned();
        if seen.insert(full.clone()) {
            out.push(full);
        }
    }
    out
}

// ------------------------------------------------------------------ chung

/// Danh sách URL ảnh của một chương, theo thứ tự.
pub fn chapter_images(http: &Client, series: &Series, ch: &Chapter) -> Result<Vec<String>, String> {
    if matches!(series.kind, Kind::Manhuagui | Kind::Mycomic) {
        sleep(Duration::from_secs(2)); // mở trang chương quá nhanh sẽ bị chặn IP
    }
    let html = get_text(http, &ch.url, Some(&series.referer)).map_err(|e| match e {
        GetErr::NotFound => t("trang chương không tồn tại (404)", "chapter page not found (404)").to_string(),
        GetErr::Other(s) => s,
    })?;
    let imgs = match &series.kind {
        Kind::Blogger => blogger_images(&html, &ch.url),
        Kind::Mangapill => selected_images(&html, &ch.url, "img.js-page"),
        Kind::Mycomic => selected_images(&html, &ch.url, "img[x-ref]"),
        Kind::Manhuagui => manhuagui_images(&html),
        Kind::Truyenggvn { sid } => {
            let slug = Regex::new(r"-chap-([^/]+?)\.html")
                .unwrap()
                .captures(&ch.url)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            truyenggvn_images(&html, &ch.url, sid, &slug)
        }
    };
    if imgs.is_empty() {
        return Err(t("không tìm thấy ảnh trong trang chương", "no images found on the chapter page").into());
    }
    Ok(imgs)
}

fn first_text(doc: &Html, sel: &str) -> Option<String> {
    let s = Selector::parse(sel).ok()?;
    let t = doc.select(&s).next()?.text().collect::<String>();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    (!t.is_empty()).then_some(t)
}

fn meta(doc: &Html, prop: &str) -> Option<String> {
    let s = Selector::parse(&format!(r#"meta[property="{prop}"]"#)).ok()?;
    doc.select(&s).next()?.value().attr("content").map(|c| c.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(chap_key("1"), (1, 0));
        assert_eq!(chap_key("1-2"), (1, 2));
        assert_eq!(chap_key("12-fix"), (12, 0));
    }

    #[test]
    fn decode() {
        assert_eq!(urlencoding_decode("Pok%C3%A9mon+X"), "Pokémon X");
        assert_eq!(urlencoding_decode("abc%2"), "abc%2");
    }

    #[test]
    fn route() {
        let c = TRUYENGGVN_RE.captures("/truyen-tranh/hanh-trinh-cua-uduchi-5804-chap-1-2.html").unwrap();
        assert_eq!(&c["series"], "/truyen-tranh/hanh-trinh-cua-uduchi-5804");
        assert_eq!(&c["sid"], "5804");
        let c = TRUYENGGVN_RE.captures("/truyen-tranh/vua-tro-choi-full-mau-4813").unwrap();
        assert_eq!(&c["sid"], "4813");
    }

    #[test]
    fn mycomic_parse() {
        let c = MYCOMIC_RE.captures("/comics/8647").unwrap();
        assert!(c.get(1).is_none() && &c[2] == "8647");
        assert_eq!(&MYCOMIC_RE.captures("/cn/comics/8647/").unwrap()[1], "/cn");

        let doc = Html::parse_document(
            r#"<div data-flux-card><div data-flux-heading>Tên</div></div>
               <div><div x-data="{ open: false }"></div>
               <div x-data="{ chapters: [{&quot;id&quot;:12,&quot;title&quot;:&quot;第02話 [}]&quot;},{&quot;id&quot;:11,&quot;title&quot;:&quot;第01話&quot;}], desc: true }">
                 <div><div> 單話 </div><div>x</div></div></div>
               <div x-data="{ chapters: [{&quot;id&quot;:20,&quot;title&quot;:&quot;第01話&quot;}] }">
                 <div><div>番外</div></div></div></div>"#,
        );
        let got = mycomic_chapters(&doc, "https://mycomic.com");
        assert_eq!(got[0].url, "https://mycomic.com/chapters/11");
        let got: Vec<_> = got.iter().map(|c| (c.group.as_str(), c.title.as_str())).collect();
        assert_eq!(got, [("單話", "第01話"), ("單話", "第02話 [}]"), ("番外", "第01話 (20)")]);

        let html = r#"<img src="/logo.png"><img x-ref="a" src="https://cdn.example/1.jpg"><img x-ref="b" src="x" data-src="https://cdn.example/2.jpg">"#;
        assert_eq!(
            selected_images(html, "https://mycomic.com/chapters/11", "img[x-ref]"),
            ["https://cdn.example/1.jpg", "https://cdn.example/2.jpg"]
        );
    }

    #[test]
    fn manhuagui_route() {
        for p in ["/comic/8647/", "/comic/8647", "/comic/8647/99.html"] {
            assert_eq!(&MANHUAGUI_RE.captures(p).unwrap()[1], "8647");
        }
        assert!(!MANHUAGUI_RE.is_match("/list/"));
    }

    #[test]
    fn manhuagui_list() {
        let doc = Html::parse_document(
            r#"<h4><span>單行本</span></h4>
               <div class="chapter-list cf" id="chapter-list-0">
                 <ul><li><a href="/comic/7/12.html" title="第02卷" class="status0"><span>第02卷<i>9p</i></span></a></li>
                     <li><a href="/comic/7/11.html" title="第01卷" class="status0"><span>第01卷<i>9p</i></span></a></li></ul>
                 <ul><li><a href="/comic/7/13.html" title="第03卷" class="status0"><span>第03卷</span></a></li></ul>
               </div>
               <h4><span>番外篇</span></h4>
               <div class="chapter-list cf" id="chapter-list-1">
                 <ul><li><a href="/comic/7/20.html" title="第01卷" class="status0"><span>第01卷</span></a></li></ul>
               </div>
               <ul><li><a href="/comic/8/1.html" title="khác">khác</a></li></ul>"#,
        );
        let got = manhuagui_chapters(&doc, "https://tw.manhuagui.com", "7");
        assert_eq!(got[0].url, "https://tw.manhuagui.com/comic/7/11.html");
        let got: Vec<_> = got.iter().map(|c| (c.group.as_str(), c.title.as_str())).collect();
        assert_eq!(
            got,
            [("單行本", "第01卷"), ("單行本", "第02卷"), ("單行本", "第03卷"), ("番外篇", "第01卷 (20)")]
        );
    }

    /// Trang mẫu tự tạo (không phải nội dung thật), nén giống cách của trang web.
    #[test]
    fn manhuagui_unpack() {
        let got = manhuagui_images(include_str!("testdata/manhuagui_chapter.html"));
        let dir = "https://i.hamreus.com/ps3/g/%E9%AC%BC%E7%9C%BC%E7%8B%82%E5%88%80/%E7%AC%AC01%E5%8D%B7";
        let q = "?e=1799999999&m=aB3_x-Y";
        assert_eq!(
            got,
            ["001.jpg.webp", "002.jpg.webp", "010%20a.jpg.webp"].map(|f| format!("{dir}/{f}{q}"))
        );
        assert!(manhuagui_images("<html></html>").is_empty());
    }

    #[test]
    fn mangapill_route() {
        let c = MANGAPILL_RE.captures("/manga/6218/samurai-deeper-kyou").unwrap();
        assert_eq!(&c[1], "6218");
        let c = MANGAPILL_RE.captures("/chapters/6218-10090100/samurai-deeper-kyou-chapter-90.1").unwrap();
        assert_eq!(&c[2], "6218");
        assert!(MANGAPILL_RE.is_match("/manga/6218"));
        assert!(!MANGAPILL_RE.is_match("/chapters"));
    }

    #[test]
    fn mangapill_parse() {
        let doc = Html::parse_document(
            r#"<a href="/chapters">Recent</a>
               <a href="/chapters/7-10010000/x-chapter-10">Chapter 10</a>
               <a href="/chapters/7-10002500/x-chapter-2.5"> Chapter 2.5 </a>
               <a href="/chapters/7-10002000/x-chapter-2">Chapter 2</a>
               <a href="/chapters/7-20002000/x-chapter-2">Chapter 2</a>
               <a href="/chapters/8-10001000/y-chapter-1">Chapter 1</a>"#,
        );
        let got = mangapill_chapters(&doc, "https://mangapill.com", "7");
        let got: Vec<_> = got.iter().map(|c| (c.title.as_str(), c.number.as_str())).collect();
        assert_eq!(
            got,
            [("Chương 2", "0002"), ("Chương 2.5", "0002.5"), ("Chương 10", "0010"), ("Chương 2 (20002000)", "")]
        );

        let html = r#"<img src="/logo.png"><img class="js-page" data-src="https://cdn.example/2/1.jpeg">
                      <img class="js-page" data-src="https://cdn.example/2/2.jpeg">"#;
        assert_eq!(
            selected_images(html, "https://mangapill.com/chapters/7-10002000/x", "img.js-page"),
            ["https://cdn.example/2/1.jpeg", "https://cdn.example/2/2.jpeg"]
        );
    }
}
