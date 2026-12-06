//! Automatic extraction of visual theme tokens (`primary`, `primaryHover`, `text`,
//! `background`, `border`, `radius`, `buttonText`, `submitBg`, `fontFamily`, `googleFont`)
//! from a crawled static site's CSS stylesheets and HTML for ECF form styling.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::forms_api::EcfThemeInput;

/// Exact set of Google Font names accepted by the ECF OpenAPI 3.1 `FormStyleInput.theme.googleFont` enum.
const ECF_GOOGLE_FONTS: &[&str] = &[
    "Roboto",
    "Open Sans",
    "Lato",
    "Montserrat",
    "Poppins",
    "Inter",
    "Nunito",
    "Nunito Sans",
    "Raleway",
    "Work Sans",
    "Rubik",
    "Quicksand",
    "DM Sans",
    "Mulish",
    "Karla",
    "Barlow",
    "Heebo",
    "Manrope",
    "Hind",
    "Cabin",
    "Josefin Sans",
    "Jost",
    "Assistant",
    "Titillium Web",
    "PT Sans",
    "Noto Sans",
    "Source Sans 3",
    "Fira Sans",
    "Oxygen",
    "Ubuntu",
    "IBM Plex Sans",
    "Overpass",
    "Varela Round",
    "Comfortaa",
    "Catamaran",
    "Exo 2",
    "Archivo",
    "Saira",
    "Red Hat Display",
    "Figtree",
    "Outfit",
    "Plus Jakarta Sans",
    "Sora",
    "Urbanist",
    "Lexend",
    "Albert Sans",
    "Space Grotesk",
    "Spline Sans",
    "Public Sans",
    "Epilogue",
    "Be Vietnam Pro",
    "Signika",
    "Kanit",
    "Prompt",
    "Mukta",
    "Rajdhani",
    "Playfair Display",
    "Merriweather",
    "Lora",
    "PT Serif",
    "Noto Serif",
    "Libre Baskerville",
    "Roboto Slab",
    "Bitter",
    "Crimson Text",
    "Crimson Pro",
    "EB Garamond",
    "Cormorant",
    "Cormorant Garamond",
    "Domine",
    "Vollkorn",
    "Zilla Slab",
    "Source Serif 4",
    "Spectral",
    "Alegreya",
    "Arvo",
    "Rokkitt",
    "Frank Ruhl Libre",
    "Cardo",
    "Bree Serif",
    "DM Serif Display",
    "DM Serif Text",
    "Prata",
    "Fraunces",
    "Oswald",
    "Bebas Neue",
    "Anton",
    "Abril Fatface",
    "Yanone Kaffeesatz",
    "Staatliches",
    "Pacifico",
    "Dancing Script",
    "Caveat",
    "Satisfy",
    "Great Vibes",
    "Shadows Into Light",
    "Indie Flower",
    "Permanent Marker",
    "Kalam",
    "Roboto Mono",
    "Space Mono",
    "JetBrains Mono",
    "Fira Code",
    "IBM Plex Mono",
    "Source Code Pro",
    "Inconsolata",
    "Courier Prime",
];

/// Vendor / utility CSS filename substrings to ignore when inferring the site's visual theme.
const IGNORED_VENDOR_CSS: &[&str] = &[
    "fontawesome",
    "font-awesome",
    "cookieconsent",
    "joomla-alert",
    "bootstrap-icons",
    "animate",
    "swiper",
    "lightbox",
    "glightbox",
    "fancybox",
    "slick",
    "owl.carousel",
    "aos.",
    "normalize",
    "reset.",
];

/// Extracts an [`EcfThemeInput`] matching the visual style of the static site in `output_dir`.
///
/// Inspects prioritized template CSS stylesheets (skipping vendor utility CSS like Font Awesome
/// and cookie banners) and optional HTML (`index.html`) for Google Fonts links.
pub fn extract_site_theme(output_dir: &Path) -> EcfThemeInput {
    let css_files = collect_prioritized_css_files(output_dir);

    let mut html_google_font: Option<String> = None;
    if let Ok(index_html) = std::fs::read_to_string(output_dir.join("index.html")) {
        html_google_font = extract_google_font_from_html(&index_html);
    }

    let mut combined_theme = ExtractedSignals::default();
    if let Some(gf) = html_google_font {
        combined_theme.html_google_font = Some(gf);
    }

    // Parse up to the top 6 prioritized template stylesheets.
    for path in css_files.into_iter().take(6) {
        if let Ok(css) = std::fs::read_to_string(&path) {
            analyze_css(&css, &mut combined_theme);
        }
    }

    finalize_theme(combined_theme)
}

#[derive(Default)]
struct ExtractedSignals {
    // Base document colors & typography
    bg_color: Option<Rgb>,
    text_color: Option<Rgb>,
    body_font_family: Option<String>,
    body_google_font: Option<String>,
    html_google_font: Option<String>,
    font_face_google_font: Option<String>,

    // Primary CTA button signals
    btn_primary_bg: Option<Rgb>,
    btn_primary_fg: Option<Rgb>,
    btn_primary_hover_bg: Option<Rgb>,

    // Fallback accent color signals
    css_var_primary: Option<Rgb>,
    link_color: Option<Rgb>,

    // Input field styling
    input_border_color: Option<Rgb>,
    input_radius: Option<String>,
    button_radius: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Relative luminance per WCAG 2.1 (0.0 = black, 1.0 = white).
    fn luminance(self) -> f64 {
        fn channel(c: u8) -> f64 {
            let s = f64::from(c) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.luminance();
        let l2 = other.luminance();
        let (bright, dark) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (bright + 0.05) / (dark + 0.05)
    }

    fn is_very_light(self) -> bool {
        self.luminance() > 0.78
    }

    fn is_neutral_gray(self) -> bool {
        let max = self.r.max(self.g).max(self.b);
        let min = self.r.min(self.g).min(self.b);
        max - min < 16
    }

    fn darken(self, factor: f64) -> Self {
        let keep = (1.0 - factor).clamp(0.0, 1.0);
        Self {
            r: (f64::from(self.r) * keep).round().clamp(0.0, 255.0) as u8,
            g: (f64::from(self.g) * keep).round().clamp(0.0, 255.0) as u8,
            b: (f64::from(self.b) * keep).round().clamp(0.0, 255.0) as u8,
        }
    }

    fn lighten(self, factor: f64) -> Self {
        let f = factor.clamp(0.0, 1.0);
        Self {
            r: (f64::from(self.r) + (255.0 - f64::from(self.r)) * f)
                .round()
                .clamp(0.0, 255.0) as u8,
            g: (f64::from(self.g) + (255.0 - f64::from(self.g)) * f)
                .round()
                .clamp(0.0, 255.0) as u8,
            b: (f64::from(self.b) + (255.0 - f64::from(self.b)) * f)
                .round()
                .clamp(0.0, 255.0) as u8,
        }
    }
}

fn finalize_theme(sig: ExtractedSignals) -> EcfThemeInput {
    let mut theme = EcfThemeInput::default();

    let bg = sig.bg_color.unwrap_or(Rgb {
        r: 255,
        g: 255,
        b: 255,
    });
    theme.background = Some(bg.to_hex());

    if let Some(txt) = sig.text_color
        && txt.contrast_ratio(bg) >= 3.0
    {
        theme.text = Some(txt.to_hex());
    }

    // Resolve primary / button styling cleanly, handling both bold brand buttons
    // (e.g. #346ba8 / #bfa279) and subtle light buttons (e.g. #ededed with #222 text).
    if let Some(btn_bg) = sig.btn_primary_bg {
        let btn_fg = sig.btn_primary_fg.unwrap_or_else(|| pick_readable_fg(btn_bg));
        if btn_bg.is_very_light() && btn_bg.is_neutral_gray() {
            // Subtle light button: keep its look via submitBg + buttonText, and pick an accent for primary.
            theme.submit_bg = Some(btn_bg.to_hex());
            theme.button_text = Some(btn_fg.to_hex());
            let accent = sig
                .css_var_primary
                .or(sig.link_color)
                .filter(|c| c.contrast_ratio(bg) >= 2.2)
                .unwrap_or(btn_fg);
            theme.primary = Some(accent.to_hex());
            theme.primary_hover = Some(compute_hover_color(accent, btn_fg, None).to_hex());
        } else {
            theme.primary = Some(btn_bg.to_hex());
            let readable_fg = if btn_fg.contrast_ratio(btn_bg) >= 3.0 {
                btn_fg
            } else {
                pick_readable_fg(btn_bg)
            };
            theme.button_text = Some(readable_fg.to_hex());
            let hover = compute_hover_color(btn_bg, readable_fg, sig.btn_primary_hover_bg);
            theme.primary_hover = Some(hover.to_hex());
        }
    } else if let Some(accent) = sig.css_var_primary.or(sig.link_color) {
        theme.primary = Some(accent.to_hex());
        let fg = pick_readable_fg(accent);
        theme.button_text = Some(fg.to_hex());
        theme.primary_hover = Some(compute_hover_color(accent, fg, None).to_hex());
    }

    // Input border color: avoid invisible white-on-white borders.
    if let Some(border) = sig.input_border_color {
        if border.contrast_ratio(bg) >= 1.12 {
            theme.border = Some(border.to_hex());
        } else {
            let fallback_border = if bg.luminance() > 0.5 {
                Rgb {
                    r: 224,
                    g: 224,
                    b: 224,
                }
            } else {
                Rgb {
                    r: 75,
                    g: 85,
                    b: 99,
                }
            };
            theme.border = Some(fallback_border.to_hex());
        }
    }

    if let Some(radius) = sig.input_radius.or(sig.button_radius) {
        theme.radius = Some(radius);
    }

    // Typography: prefer body/html font over @font-face / <link>.
    if let Some(gf) = sig
        .body_google_font
        .or(sig.html_google_font)
        .or(sig.font_face_google_font)
    {
        theme.font_family = Some(format!(
            "\"{gf}\", system-ui, -apple-system, \"Segoe UI\", Roboto, sans-serif"
        ));
        theme.google_font = Some(gf);
    } else if let Some(ff) = sig.body_font_family {
        theme.font_family = Some(ff);
    }

    theme.max_width = Some("100%".to_string());

    theme
}

fn pick_readable_fg(bg: Rgb) -> Rgb {
    let white = Rgb {
        r: 255,
        g: 255,
        b: 255,
    };
    let dark = Rgb {
        r: 31,
        g: 41,
        b: 55,
    };
    if white.contrast_ratio(bg) >= dark.contrast_ratio(bg) {
        white
    } else {
        dark
    }
}

fn compute_hover_color(primary: Rgb, fg: Rgb, candidate_hover: Option<Rgb>) -> Rgb {
    if let Some(cand) = candidate_hover
        && cand != primary
        && cand.contrast_ratio(fg) >= 3.0
    {
        return cand;
    }
    if primary.luminance() < 0.08 {
        primary.lighten(0.16)
    } else {
        primary.darken(0.12)
    }
}

// ============================================================================
// CSS scanning & declaration parsing
// ============================================================================

fn analyze_css(raw_css: &str, sig: &mut ExtractedSignals) {
    let cleaned = strip_css_comments(raw_css);
    let mut vars: HashMap<String, String> = HashMap::new();

    for (selector_raw, body) in iter_simple_css_rules(&cleaned) {
        let sel = selector_raw.trim();
        if sel.is_empty() || sel.starts_with("@media") || sel.starts_with("@keyframes") {
            continue;
        }

        if sel.eq_ignore_ascii_case("@font-face") {
            if sig.font_face_google_font.is_none()
                && let Some(ff) = find_decl(body, "font-family")
                && let Some(gf) = match_google_font_from_family(&ff)
            {
                sig.font_face_google_font = Some(gf);
            }
            continue;
        }

        if sel.starts_with('@') {
            continue;
        }

        let selectors: Vec<&str> = sel.split(',').map(str::trim).collect();

        // Collect CSS custom properties from :root
        if selectors.contains(&":root") {
            for (k, v) in iter_decls(body) {
                if k.starts_with("--") {
                    vars.insert(k.to_ascii_lowercase(), v.to_string());
                }
            }
            if sig.css_var_primary.is_none() {
                for var_name in [
                    "--primary",
                    "--color-primary",
                    "--brand-color",
                    "--accent",
                    "--accent-color",
                    "--bs-primary",
                    "--bs-blue",
                ] {
                    if let Some(val) = vars.get(var_name)
                        && let Some(rgb) = parse_css_color(val)
                        // Ignore stock Bootstrap default blue unless explicitly set as primary
                        && !(var_name == "--bs-blue"
                            && rgb
                                == Rgb {
                                    r: 13,
                                    g: 110,
                                    b: 253,
                                })
                    {
                        sig.css_var_primary = Some(rgb);
                        break;
                    }
                }
            }
            if sig.text_color.is_none()
                && let Some(val) = vars.get("--bs-body-color").or_else(|| vars.get("--text-color"))
                && let Some(rgb) = parse_css_color(val)
            {
                sig.text_color = Some(rgb);
            }
            if sig.bg_color.is_none()
                && let Some(val) = vars.get("--bs-body-bg").or_else(|| vars.get("--bg-color"))
                && let Some(rgb) = parse_css_color(val)
            {
                sig.bg_color = Some(rgb);
            }
            if sig.input_border_color.is_none()
                && let Some(val) = vars.get("--bs-border-color")
                && let Some(rgb) = parse_css_color(val)
            {
                sig.input_border_color = Some(rgb);
            }
        }

        // Document base: html / body
        if selectors
            .iter()
            .any(|s| s.eq_ignore_ascii_case("html") || s.eq_ignore_ascii_case("body"))
        {
            if sig.bg_color.is_none()
                && let Some(bg_val) =
                    find_decl(body, "background-color").or_else(|| find_decl(body, "background"))
                && let Some(rgb) = extract_first_color(&bg_val)
            {
                sig.bg_color = Some(rgb);
            }
            if sig.text_color.is_none()
                && let Some(col_val) = find_decl(body, "color")
                && let Some(rgb) = parse_css_color(&col_val)
            {
                sig.text_color = Some(rgb);
            }
            if sig.body_google_font.is_none() {
                if let Some(ff) = find_decl(body, "font-family") {
                    if let Some(gf) = match_google_font_from_family(&ff) {
                        sig.body_google_font = Some(gf);
                    } else if sig.body_font_family.is_none() && is_usable_font_family(&ff) {
                        sig.body_font_family = Some(ff);
                    }
                } else if let Some(font_shorthand) = find_decl(body, "font")
                    && let Some(gf) = match_google_font_from_family(&font_shorthand)
                {
                    sig.body_google_font = Some(gf);
                }
            }
        }

        // Primary buttons
        if selectors.iter().any(|s| is_primary_button_selector(s)) {
            if sig.btn_primary_bg.is_none()
                && let Some(bg_val) =
                    find_decl(body, "background-color").or_else(|| find_decl(body, "background"))
                && let Some(rgb) = extract_first_color(&bg_val)
            {
                sig.btn_primary_bg = Some(rgb);
            }
            if sig.btn_primary_fg.is_none()
                && let Some(fg_val) = find_decl(body, "color")
                && let Some(rgb) = parse_css_color(&fg_val)
            {
                sig.btn_primary_fg = Some(rgb);
            }
            if sig.button_radius.is_none()
                && let Some(rad_val) = find_decl(body, "border-radius")
                && let Some(norm) = normalize_radius(&rad_val)
            {
                sig.button_radius = Some(norm);
            }
        }

        // Primary button hover
        if selectors.iter().any(|s| is_primary_button_hover_selector(s))
            && sig.btn_primary_hover_bg.is_none()
            && let Some(bg_val) =
                find_decl(body, "background-color").or_else(|| find_decl(body, "background"))
            && let Some(rgb) = extract_first_color(&bg_val)
        {
            sig.btn_primary_hover_bg = Some(rgb);
        }

        // Generic button radius fallback
        if selectors
            .iter()
            .any(|s| matches!(*s, ".uk-button" | ".btn" | "button"))
            && sig.button_radius.is_none()
            && let Some(rad_val) = find_decl(body, "border-radius")
            && let Some(norm) = normalize_radius(&rad_val)
        {
            sig.button_radius = Some(norm);
        }

        // Links (fallback accent color)
        if selectors
            .iter()
            .any(|s| matches!(*s, "a" | ".uk-link"))
            && sig.link_color.is_none()
            && let Some(col_val) = find_decl(body, "color")
            && let Some(rgb) = parse_css_color(&col_val)
        {
            sig.link_color = Some(rgb);
        }

        // Input fields (border & radius)
        if selectors.iter().any(|s| is_input_selector(s)) {
            if sig.input_radius.is_none()
                && let Some(rad_val) = find_decl(body, "border-radius")
                && let Some(norm) = normalize_radius(&rad_val)
            {
                sig.input_radius = Some(norm);
            }
            if sig.input_border_color.is_none()
                && let Some(b_val) =
                    find_decl(body, "border-color").or_else(|| find_decl(body, "border"))
                && let Some(rgb) = extract_first_color(&b_val)
            {
                sig.input_border_color = Some(rgb);
            }
        }
    }
}

fn is_primary_button_selector(sel: &str) -> bool {
    matches!(
        sel,
        ".uk-button-primary"
            | ".btn-primary"
            | "button.btn-primary"
            | "a.btn-primary"
            | "button[type=\"submit\"]"
            | "button[type=submit]"
            | "input[type=\"submit\"]"
            | "input[type=submit]"
    )
}

fn is_primary_button_hover_selector(sel: &str) -> bool {
    matches!(
        sel,
        ".uk-button-primary:hover"
            | ".uk-button-primary:focus"
            | ".btn-primary:hover"
            | ".btn-primary:focus"
    )
}

fn is_input_selector(sel: &str) -> bool {
    matches!(
        sel,
        ".uk-input"
            | ".form-control"
            | "input[type=\"text\"]"
            | "input[type=text]"
            | "input[type=\"email\"]"
            | "input[type=email]"
            | "textarea"
    )
}

/// Iterates over simple `selector { declarations }` blocks, skipping nested `@media`/`@keyframes`
/// interiors cleanly so mobile/dark overrides don't overwrite base rules.
fn iter_simple_css_rules(css: &str) -> Vec<(&str, &str)> {
    let mut rules = Vec::new();
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut start = 0;

    while i < len {
        match bytes[i] {
            b';' => {
                // Skip top-level statements like `@charset "...";` or `@import "...";`
                start = i + 1;
                i += 1;
            }
            b'{' => {
                let selector = css[start..i].trim();
                let body_start = i + 1;
                let mut depth = 1usize;
                i += 1;
                while i < len && depth > 0 {
                    match bytes[i] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'"' | b'\'' => {
                            let quote = bytes[i];
                            i += 1;
                            while i < len {
                                if bytes[i] == b'\\' {
                                    i += 2;
                                    continue;
                                }
                                if bytes[i] == quote {
                                    break;
                                }
                                i += 1;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                let body_end = i.saturating_sub(1);
                if body_end >= body_start {
                    let body = &css[body_start..body_end];
                    if !body.contains('{') {
                        rules.push((selector, body));
                    }
                }
                start = i;
            }
            _ => {
                i += 1;
            }
        }
    }

    rules
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
        } else {
            let ch = css[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn iter_decls(body: &str) -> impl Iterator<Item = (&str, &str)> {
    body.split(';').filter_map(|decl| {
        let (prop, val) = decl.split_once(':')?;
        let prop = prop.trim();
        let val = val
            .trim()
            .trim_end_matches("!important")
            .trim();
        if prop.is_empty() || val.is_empty() {
            None
        } else {
            Some((prop, val))
        }
    })
}

fn find_decl(body: &str, prop_name: &str) -> Option<String> {
    let mut found = None;
    for (k, v) in iter_decls(body) {
        if k.eq_ignore_ascii_case(prop_name) {
            found = Some(v.to_string());
        }
    }
    found
}

fn extract_first_color(val: &str) -> Option<Rgb> {
    if let Some(rgb) = parse_css_color(val) {
        return Some(rgb);
    }
    // Look for a hex token or rgb(...) inside a shorthand like `2px solid #f5f5f5` or `#fff url(...)`.
    for token in val.split_ascii_whitespace() {
        let cleaned = token.trim_matches(|c: char| c == ',' || c == ';');
        if let Some(rgb) = parse_css_color(cleaned) {
            return Some(rgb);
        }
    }
    if let Some(idx) = val.to_ascii_lowercase().find("rgb(")
        && let Some(end) = val[idx..].find(')')
    {
        return parse_css_color(&val[idx..=idx + end]);
    }
    None
}

fn parse_css_color(raw: &str) -> Option<Rgb> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty()
        || matches!(
            s.as_str(),
            "transparent" | "inherit" | "initial" | "unset" | "currentcolor" | "none"
        )
        || s.contains("var(")
    {
        return None;
    }

    if let Some(hex) = s.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(Rgb { r, g, b })
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Rgb { r, g, b })
            }
            8 => {
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                if a < 128 {
                    return None;
                }
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Rgb { r, g, b })
            }
            _ => None,
        };
    }

    if let Some(inner) = s.strip_prefix("rgb(").and_then(|x| x.strip_suffix(')')) {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            return Some(Rgb { r, g, b });
        }
    }

    if let Some(inner) = s.strip_prefix("rgba(").and_then(|x| x.strip_suffix(')')) {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 4 {
            let alpha = parts[3].parse::<f64>().ok()?;
            if alpha < 0.5 {
                return None;
            }
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            return Some(Rgb { r, g, b });
        }
    }

    match s.as_str() {
        "white" => Some(Rgb {
            r: 255,
            g: 255,
            b: 255,
        }),
        "black" => Some(Rgb { r: 0, g: 0, b: 0 }),
        _ => None,
    }
}

fn normalize_radius(raw: &str) -> Option<String> {
    let first = raw.split_ascii_whitespace().next()?.trim();
    if first == "0" || first == "0px" || first == "0rem" || first == "0em" {
        return Some("0px".to_string());
    }
    if let Some(num) = first.strip_suffix("px")
        && let Ok(val) = num.parse::<f64>()
        && (0.0..=32.0).contains(&val)
    {
        return Some(format!("{}px", val.round() as u32));
    }
    if let Some(num) = first.strip_suffix("rem")
        && let Ok(val) = num.parse::<f64>()
        && (0.0..=2.0).contains(&val)
    {
        return Some(format!("{}px", (val * 16.0).round() as u32));
    }
    None
}

fn match_google_font_from_family(raw_family: &str) -> Option<String> {
    for part in raw_family.split(',') {
        let mut candidate = part.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        // Handle CSS `font:` shorthand like `300 14px / 20px 'Roboto'`
        if let Some(q_start) = part.find(['\'', '"']) {
            let quote = part.as_bytes()[q_start] as char;
            if let Some(rel_end) = part[q_start + 1..].find(quote) {
                candidate = part[q_start + 1..q_start + 1 + rel_end].trim();
            }
        }
        if let Some(matched) = match_ecf_google_font(candidate) {
            return Some(matched);
        }
    }
    None
}

fn match_ecf_google_font(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    ECF_GOOGLE_FONTS
        .iter()
        .find(|&&f| f.eq_ignore_ascii_case(trimmed))
        .map(|&f| f.to_string())
}

fn is_usable_font_family(ff: &str) -> bool {
    let lower = ff.to_ascii_lowercase();
    !lower.contains("awesome")
        && !lower.contains("icomoon")
        && !lower.contains("var(")
        && !matches!(lower.trim(), "inherit" | "initial" | "unset")
}

fn extract_google_font_from_html(html: &str) -> Option<String> {
    let re = Regex::new(r#"fonts\.googleapis\.com/css2?\?[^"'<>]*family=([^"'<>&]+)"#).ok()?;
    for caps in re.captures_iter(html) {
        if let Some(raw_fam) = caps.get(1) {
            let family = raw_fam
                .as_str()
                .split(':')
                .next()
                .unwrap_or("")
                .replace('+', " ")
                .replace("%20", " ");
            if let Some(matched) = match_ecf_google_font(&family) {
                return Some(matched);
            }
        }
    }
    None
}

// ============================================================================
// Stylesheet discovery & prioritization
// ============================================================================

fn collect_prioritized_css_files(root: &Path) -> Vec<PathBuf> {
    let mut all_css: Vec<PathBuf> = Vec::new();
    walk_css(root, &mut all_css);

    let mut scored: Vec<(u8, u64, PathBuf)> = Vec::new();
    for path in all_css {
        let rel_lower = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_ascii_lowercase();

        if IGNORED_VENDOR_CSS.iter().any(|bad| rel_lower.contains(bad)) {
            continue;
        }

        let priority: u8 = if rel_lower.contains("templates/")
            || rel_lower.contains("media/template")
            || rel_lower.contains("/theme")
        {
            3
        } else if rel_lower.contains("custom")
            || rel_lower.contains("style")
            || rel_lower.contains("main")
            || rel_lower.contains("template")
        {
            2
        } else {
            1
        };

        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        scored.push((priority, size, path));
    }

    // Highest priority first, then largest stylesheet first (e.g. theme.20.css before tiny overrides).
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    scored.into_iter().map(|(_, _, p)| p).collect()
}

fn walk_css(current: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_css(&path, out);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("css"))
        {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn extracts_yootheme_colors_radius_and_google_font_ignoring_vendor_css() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();

        std::fs::create_dir_all(root.join("templates/yootheme/css")).unwrap();
        std::fs::create_dir_all(root.join("cookieconsent")).unwrap();

        std::fs::write(
            root.join("cookieconsent/cookieconsent.css"),
            ":root{--cc-bg:#000;--cc-text:#ff0000;} html{background:#000;color:#ff0000;}",
        )
        .unwrap();

        std::fs::write(
            root.join("templates/yootheme/css/theme.20.css"),
            r#"
            /* Theme CSS */
            html{font-family:Poppins;background:#fff;color:#424242}
            .uk-button-primary{background-color:#346ba8;color:#fff;border:2px solid transparent}
            .uk-button-primary:hover{background-color:#f7f7f7;color:#424242}
            .uk-input,.uk-select,.uk-textarea{border-radius:0;border:2px solid #e0e0e0}
            "#,
        )
        .unwrap();

        let theme = extract_site_theme(root);
        assert_eq!(theme.primary.as_deref(), Some("#346ba8"));
        assert_eq!(theme.button_text.as_deref(), Some("#ffffff"));
        // Light #f7f7f7 hover would fail contrast against white buttonText, so darkened primary is computed instead.
        assert_ne!(theme.primary_hover.as_deref(), Some("#f7f7f7"));
        assert!(theme.primary_hover.is_some());
        assert_eq!(theme.text.as_deref(), Some("#424242"));
        assert_eq!(theme.background.as_deref(), Some("#ffffff"));
        assert_eq!(theme.border.as_deref(), Some("#e0e0e0"));
        assert_eq!(theme.radius.as_deref(), Some("0px"));
        assert_eq!(theme.google_font.as_deref(), Some("Poppins"));
        assert_eq!(theme.max_width.as_deref(), Some("100%"));
    }

    #[test]
    fn handles_subtle_light_button_and_google_fonts_html_link() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();

        std::fs::create_dir_all(root.join("templates/custom/css")).unwrap();
        std::fs::write(
            root.join("index.html"),
            r#"<html><head><link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=DM+Sans:wght@400;600&display=swap"></head></html>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("templates/custom/css/style.css"),
            r#"
            body { background: #ffffff; color: #6c6d74; }
            a { color: #b5a59a; }
            .btn-primary { background-color: #ededed; color: #222; border-radius: 6px; }
            "#,
        )
        .unwrap();

        let theme = extract_site_theme(root);
        assert_eq!(theme.submit_bg.as_deref(), Some("#ededed"));
        assert_eq!(theme.button_text.as_deref(), Some("#222222"));
        assert_eq!(theme.primary.as_deref(), Some("#b5a59a"));
        assert_eq!(theme.radius.as_deref(), Some("6px"));
        assert_eq!(theme.google_font.as_deref(), Some("DM Sans"));
    }
}
