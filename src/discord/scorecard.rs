use super::{ApiMatchDetail, Friends, TEAM_NAMES, format_duration, format_thousands, friend_name};
use resvg::{
    tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform},
    usvg,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinSet};

#[derive(Debug, Default, Clone, Deserialize)]
pub(super) struct Timeline {
    pub(super) t: Vec<u32>,
    pub(super) souls: Vec<u32>,
    #[serde(default)]
    pub(super) jungle: Option<u32>,
    #[serde(default)]
    pub(super) neutrals: Option<u32>,
    #[serde(default)]
    pub(super) death_loss: Option<u32>,
}

static RENDERS: Semaphore = Semaphore::const_new(2);
const COLORS: [&str; 2] = ["#ffb46b", "#77c6ff"];
const ASSETS: &str = "https://assets-bucket.deadlock-api.com/assets-api-res/";

struct Image {
    url: String,
    x: i32,
    y: i32,
    size: u32,
    fallback: String,
}

pub(super) fn escape(value: &str, limit: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn layout(detail: &ApiMatchDetail, friends: &Friends) -> (String, Vec<Image>) {
    let mut images = vec![];
    let mut svg = String::new();
    let duration = format_duration(detail.duration_s);
    write!(svg,r##"<text x="40" y="52" font-size="29" font-weight="bold">SINGULARITY</text><text x="1280" y="50" text-anchor="end" fill="#b5c3dd">MATCH {}   /   {duration}</text>"##,detail.match_id).unwrap();
    let best = detail
        .players
        .iter()
        .map(|p| p.impact.score)
        .max_by(f64::total_cmp);
    let leaders = detail
        .players
        .iter()
        .filter(|p| Some(p.impact.score) == best)
        .count();
    let mut y = 82;
    for (team, color) in COLORS.iter().enumerate() {
        let players: Vec<_> = detail
            .players
            .iter()
            .filter(|p| p.team == team as i32)
            .take(6)
            .collect();
        let winner = if detail.winning_team == team as i32 {
            "  /  WIN"
        } else {
            ""
        };
        write!(
            svg,
            r##"<text x="40" y="{}" fill="{color}" font-weight="bold">{}{winner}</text>"##,
            y + 20,
            TEAM_NAMES[team]
        )
        .unwrap();
        for (x, label) in [
            (400, "K / D / A"),
            (540, "DAMAGE"),
            (650, "HEAL"),
            (748, "SOULS"),
            (878, "LAST SIX UNSOLD ITEMS"),
        ] {
            write!(
                svg,
                r##"<text x="{x}" y="{}" font-size="15" fill="#98a8c3">{label}</text>"##,
                y + 20
            )
            .unwrap();
        }
        y += 34;
        for p in players {
            let friend = friend_name(p, friends);
            let fill = if friend.is_some() {
                "#283851"
            } else {
                "#192335"
            };
            let label = escape(friend.unwrap_or(""), 22);
            let hero = escape(&p.hero.name, 19);
            let star =
                if Some(p.impact.score) == best && leaders <= 2 && leaders < detail.players.len() {
                    "MVP"
                } else {
                    ""
                };
            write!(svg,r##"<rect x="36" y="{y}" width="1248" height="54" rx="6" fill="{fill}"/><rect x="36" y="{y}" width="5" height="54" fill="{color}"/><text x="108" y="{}" font-weight="bold">{hero}</text><text x="108" y="{}" font-size="16" fill="{color}">{label}</text><text x="326" y="{}" fill="#ffda7b" font-weight="bold">{star}</text>"##,y+23,y+44,y+34).unwrap();
            for (x, text) in [
                (400, format!("{} / {} / {}", p.kills, p.deaths, p.assists)),
                (540, format_thousands(p.hero_damage)),
                (650, format_thousands(p.healing)),
                (748, format_thousands(p.souls)),
            ] {
                write!(svg, r#"<text x="{x}" y="{}">{text}</text>"#, y + 34).unwrap();
            }
            if let Some(url) = &p.hero.icon {
                images.push(Image {
                    url: url.clone(),
                    x: 48,
                    y: y + 2,
                    size: 50,
                    fallback: String::new(),
                });
            }
            let mut items = p
                .build
                .iter()
                .filter(|i| i.kind == "item" && i.sold_t.is_none())
                .rev()
                .take(6)
                .collect::<Vec<_>>();
            items.reverse();
            for (i, item) in items.iter().enumerate() {
                let x = 878 + 66 * i as i32;
                let initials = item
                    .name
                    .split_whitespace()
                    .filter_map(|word| word.chars().next())
                    .collect::<String>();
                images.push(Image {
                    url: item.icon.clone().unwrap_or_default(),
                    x,
                    y: y + 5,
                    size: 44,
                    fallback: if initials.chars().count() > 1 {
                        escape(&initials, 4)
                    } else {
                        escape(&item.name, 5)
                    },
                });
            }
            y += 59;
        }
        y += 16;
    }
    let samples = soul_leads(detail);
    let peak = samples.values().map(|lead| lead.abs()).max().unwrap_or(0);
    if peak > 0 {
        write!(svg,r##"<g transform="translate(0 {y})"><text x="40" y="46" fill="#bfcee6" font-size="16">SOUL LEAD  /  PEAK {peak}</text><text x="1270" y="46" text-anchor="end" font-size="16"><tspan fill="{}">▲ {}</tspan>   /   <tspan fill="{}">▼ {}</tspan></text><path d="M40 126 H1280" stroke="#50617a"/>"##,COLORS[0],TEAM_NAMES[0],COLORS[1],TEAM_NAMES[1]).unwrap();
        let mut last_label = 0;
        for (t, lead) in samples {
            let x = 40 + 1210 * u64::from(t) / u64::from(detail.duration_s.max(1));
            if x >= last_label + 80 {
                write!(svg,r##"<text x="{x}" y="214" font-size="15" fill="#98a8c3" text-anchor="middle">{}</text>"##,format_duration(t)).unwrap();
                last_label = x;
            }
            let height = (lead.abs() * 64 / peak).max(i64::from(lead != 0));
            let top = if lead >= 0 { 126 - height } else { 126 };
            write!(
                svg,
                r#"<rect x="{x}" y="{top}" width="22" height="{height}" fill="{}"/>"#,
                COLORS[usize::from(lead < 0)]
            )
            .unwrap();
        }
        svg.push_str("</g>");
        y += 230;
    } else if !samples.is_empty() {
        write!(svg,r##"<text x="40" y="{}" fill="#bfcee6" font-size="16">SOULS  /  TIED AT EVERY SNAPSHOT</text>"##,y+24).unwrap();
        y += 50;
    }
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="1320" height="{y}" font-family="DejaVu Sans,Arial,sans-serif" fill="#edf3ff" font-size="20"><rect width="1320" height="{y}" fill="#0f1521"/>{svg}"##
    );
    (svg, images)
}

pub(super) fn soul_leads(detail: &ApiMatchDetail) -> BTreeMap<u32, i64> {
    let mut samples = BTreeMap::new();
    for p in &detail.players {
        for (&t, &souls) in p.timeline.t.iter().zip(&p.timeline.souls) {
            let (count, lead) = samples.entry(t).or_insert((0, 0i64));
            *count += 1;
            *lead += if p.team == 0 {
                i64::from(souls)
            } else {
                -i64::from(souls)
            };
        }
    }
    samples
        .into_iter()
        .filter_map(|(t, (count, lead))| (count == detail.players.len()).then_some((t, lead)))
        .collect()
}

async fn download(client: reqwest::Client, url: String) -> Option<(String, Vec<u8>)> {
    let mut response = client
        .get(&url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some((url, bytes))
}

fn raster(svg: &str) -> anyhow::Result<Pixmap> {
    let fonts = usvg::FontdbResolver::system();
    let tree = usvg::Tree::from_str(
        svg,
        &usvg::Options::default(),
        &usvg::Resolvers {
            font: &fonts,
            ..Default::default()
        },
    )?;
    let size = tree.size().to_int_size();
    let mut canvas = Pixmap::new(size.width(), size.height())
        .ok_or_else(|| anyhow::anyhow!("invalid chart dimensions"))?;
    resvg::render(&tree, Transform::identity(), &mut canvas.as_mut());
    Ok(canvas)
}

pub(super) async fn chart(svg: String) -> Option<serenity::all::CreateAttachment> {
    let permit = RENDERS.try_acquire().ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let bytes = raster(&svg).ok()?.encode_png().ok()?;
        Some(serenity::all::CreateAttachment::bytes(
            bytes,
            "singularity.png",
        ))
    })
    .await
    .ok()
    .flatten()
}

pub(super) async fn generate(
    detail: ApiMatchDetail,
    friends: Vec<(String, String)>,
) -> anyhow::Result<Vec<u8>> {
    let (svg, images) = layout(&detail, &friends);
    render(svg, images).await
}

pub(super) async fn strip(
    title: &str,
    rows: Vec<(Option<String>, String, String)>,
) -> Option<serenity::all::CreateAttachment> {
    if rows.is_empty() {
        return None;
    }
    let mut svg = super::charts::canvas(80 + rows.len().div_ceil(2) * 80);
    write!(
        svg,
        r#"<text x="30" y="45" font-size="27" font-weight="bold">{}</text>"#,
        escape(title, 50)
    )
    .unwrap();
    let mut images = vec![];
    for (i, (icon, label, value)) in rows.into_iter().enumerate() {
        let x = 25 + (i % 2) as i32 * 460;
        let y = 68 + (i / 2) as i32 * 80;
        write!(svg,r##"<g transform="translate({x} {y})"><rect width="430" height="70" rx="9" fill="#1c2639"/><text x="80" y="29" font-weight="bold">{}</text><text x="80" y="55" font-size="18" fill="#b7cced">{}</text></g>"##,escape(&label,25),escape(&value,32)).unwrap();
        images.push(Image {
            url: icon.unwrap_or_default(),
            x: x + 9,
            y: y + 8,
            size: 54,
            fallback: format!("{}", i + 1),
        });
    }
    let bytes = render(svg, images).await.ok()?;
    Some(serenity::all::CreateAttachment::bytes(
        bytes,
        "highlights.png",
    ))
}

async fn render(mut svg: String, images: Vec<Image>) -> anyhow::Result<Vec<u8>> {
    let permit = RENDERS.try_acquire()?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?;
    let mut jobs = JoinSet::new();
    let mut seen = HashSet::new();
    let mut assets = HashMap::new();
    let _ = tokio::time::timeout(Duration::from_secs(7), async {
        for image in &images {
            if !image.url.starts_with(ASSETS)
                || !image.url.ends_with(".png")
                || !seen.insert(&image.url)
            {
                continue;
            }
            if jobs.len() >= 8
                && let Some(Ok(Some((url, bytes)))) = jobs.join_next().await
            {
                assets.insert(url, bytes);
            }
            jobs.spawn(download(client.clone(), image.url.clone()));
        }
        while let Some(result) = jobs.join_next().await {
            if let Ok(Some((url, bytes))) = result {
                assets.insert(url, bytes);
            }
        }
    })
    .await;
    jobs.abort_all();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        for image in &images {
            if !image.fallback.is_empty() && !assets.contains_key(&image.url) {
                write!(svg, r##"<text x="{}" y="{}" text-anchor="middle" font-size="14" fill="#b5c3dd">{}</text>"##,image.x+22,image.y+27,image.fallback).unwrap();
            }
        }
        svg.push_str("</svg>");
        let mut canvas = raster(&svg)?;
        for image in images {
            let Some(bytes) = assets.get(&image.url) else {
                continue;
            };
            if bytes.len() < 24
                || !bytes[16..24]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|v| u32::from_be_bytes(*v) <= 2048)
            {
                continue;
            }
            let Ok(icon) = Pixmap::decode_png(bytes) else {
                continue;
            };
            let size = image.size as f32;
            let transform =
                Transform::from_scale(size / icon.width() as f32, size / icon.height() as f32)
                    .post_translate(image.x as f32, image.y as f32);
            canvas.draw_pixmap(
                0,
                0,
                icon.as_ref(),
                &PixmapPaint {
                    quality: FilterQuality::Bilinear,
                    ..Default::default()
                },
                transform,
                None,
            );
        }
        Ok(canvas.encode_png()?)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn scorecard_renders_without_a_cdn_and_escapes_friend_names() {
        let mut detail = super::super::tests::sample_match();
        let first = &mut detail.players[0];
        first.build = serde_json::from_value(serde_json::json!([
            {"kind":"item","name":"Spirit <&>","t":35},
            {"kind":"item","name":"Sold","t":10,"sold_t":60}
        ]))
        .unwrap();
        let friends = vec![(first.hero.name.clone(), "Foo <&> Bar".to_owned())];
        let (svg, images) = layout(&detail, &friends);
        assert!(svg.contains("Foo &lt;&amp;&gt; Bar"));
        assert_eq!(images.len(), 1);
        let png = generate(detail, friends).await.unwrap();
        let card = Pixmap::decode_png(&png).unwrap();
        assert_eq!(card.width(), 1320);
        assert!(card.height() < 1120);
    }

    #[test]
    fn equal_economies_never_show_a_fictitious_lead() {
        let mut detail = super::super::tests::sample_match();
        detail.players.truncate(2);
        for player in &mut detail.players {
            player.timeline.t = vec![180, 360];
            player.timeline.souls = vec![5600, 13000];
        }
        let (svg, _) = layout(&detail, &[]);
        assert!(svg.contains("TIED AT EVERY SNAPSHOT"));
        assert!(!svg.contains("PEAK"));
    }

    #[tokio::test]
    #[ignore = "needs SINGULARITY_PREVIEW_MATCH and network access to assets"]
    async fn preview() {
        let file = std::env::var("SINGULARITY_PREVIEW_MATCH").unwrap();
        let detail = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let bytes = generate(detail, vec![]).await.unwrap();
        std::fs::write(format!("{file}.png"), bytes).unwrap();
    }
}
