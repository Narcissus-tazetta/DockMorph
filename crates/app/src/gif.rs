//! gpui の img() は GIF のコマ送りで、描画が止まっていた時間を「1 描画につき 1 コマ」で後から取り返す。
//! 背面にあったウィンドウを前に出すと、溜まった分を画面の更新ごとに送るので長いあいだ早送りになる。
//! そこで GIF は自前でコマに分け、経過時刻から今のコマを決める。
//!
//! 動く GIF は置き場所(placeholder)だけをページに置き、絵はウィンドウの最上層の `GifLayer` が描く。
//! gpui はビューの再描画を祖先のビューへ伝えるので、ページの中で GIF を描き直すとページ全体のレイアウトを
//! コマごとにやり直すことになる(実測でウィンドウを開いている間 6.5%)。最上層に分ければ、コマ送りで
//! 描き直すのはこの層とルートだけになり、ページ側はキャッシュしたまま使える。

use dockmorph_core::tr;
use gpui::{
    canvas, div, img, prelude::*, px, AnyElement, App, Bounds, ContentMask, Context, Corners, ElementId, EntityId, ImageSource, ObjectFit, Pixels,
    RenderImage, Task, WeakEntity, Window,
};
use image::{codecs::gif::GifDecoder, imageops, AnimationDecoder, Frame, RgbaImage};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Dock のプラグイン(Plugin.swift)と同じ規則にして、UI と Dock で速さと見た目を揃える
const MAX_PIXELS: u32 = 256;
const MIN_DELAY_MS: u64 = 20;
const FALLBACK_DELAY_MS: u64 = 100;

struct Anim {
    frames: Vec<Arc<RenderImage>>,
    ends_ms: Vec<u64>,
}

impl Anim {
    /// 今のコマと、次のコマに変わるまでの時間
    fn at(&self, elapsed: Duration) -> (Arc<RenderImage>, Option<Duration>) {
        let total = *self.ends_ms.last().expect("a GIF has at least one frame");
        if self.frames.len() == 1 {
            return (self.frames[0].clone(), None);
        }
        let t = elapsed.as_millis() as u64 % total;
        let i = self.ends_ms.iter().position(|&end| t < end).expect("t is below total");
        (self.frames[i].clone(), Some(Duration::from_millis(self.ends_ms[i] - t)))
    }
}

enum Slot {
    Loading(#[allow(dead_code)] Task<()>),
    Ready(Arc<Anim>),
    Failed,
}

/// 置き場所。ページのビューが描かれたときに記録し、キャッシュから使い回されている間は前回の値を使う
struct Placed {
    path: PathBuf,
    bounds: Bounds<Pixels>,
    mask: ContentMask<Pixels>,
    radius: Pixels,
}

struct Inner {
    start: Instant,
    slots: HashMap<PathBuf, Slot>,
    placed: Vec<Placed>,
    layer: Option<WeakEntity<GifLayer>>,
    wake: Option<Task<()>>,
}

/// ウィンドウ内のビューで共有する GIF のコマの置き場
#[derive(Clone)]
pub struct Gifs(Rc<RefCell<Inner>>);

pub fn is_gif(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

impl Gifs {
    pub fn new() -> Self {
        Gifs(Rc::new(RefCell::new(Inner { start: Instant::now(), slots: HashMap::new(), placed: vec![], layer: None, wake: None })))
    }

    /// 止め絵の画像。GIF は最初のコマ。読み込み中は None(枠だけ出す)で、読み終えたら `requester` を描き直させる
    pub fn still(&self, path: &Path, requester: EntityId, cx: &mut App) -> Option<ImageSource> {
        if !is_gif(path) {
            return Some(path.to_path_buf().into());
        }
        match self.0.borrow().slots.get(path) {
            Some(Slot::Ready(anim)) => return Some(anim.frames[0].clone().into()),
            // 読めない GIF は gpui に任せる(img() の失敗時の表示になる)
            Some(Slot::Failed) => return Some(path.to_path_buf().into()),
            Some(Slot::Loading(_)) => return None,
            None => {}
        }
        self.load(path, requester, cx);
        None
    }

    /// 動く画像の置き場所。GIF の絵は `GifLayer` が描く。GIF でなければ普通の img()
    pub fn animated(&self, path: &Path, id: impl Into<ElementId>, size: f32, radius: f32, requester: EntityId, cx: &mut App) -> AnyElement {
        if !is_gif(path) || matches!(self.0.borrow().slots.get(path), Some(Slot::Failed)) {
            return img(path.to_path_buf()).id(id).size(px(size)).flex_none().rounded(px(radius)).into_any_element();
        }
        if !self.0.borrow().slots.contains_key(path) {
            self.load(path, requester, cx);
        }
        let inner = self.0.clone();
        let path = path.to_path_buf();
        div()
            .id(id)
            .size(px(size))
            .flex_none()
            .child(
                canvas(
                    move |bounds, window, _| {
                        let mask = window.content_mask();
                        inner.borrow_mut().placed.push(Placed { path, bounds, mask, radius: px(radius) });
                    },
                    |_, _, _, _| {},
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// 置き場所を持つビューを描き直す前に呼ぶ。キャッシュから使い回されたときは呼ばれないので、前回の置き場所が残る
    pub fn clear_placements(&self) {
        self.0.borrow_mut().placed.clear();
    }

    /// `live` に無い GIF のコマを手放す。RenderImage はウィンドウのテクスチャに載ったまま残るので、明示的に外す
    pub fn retain(&self, live: &HashSet<PathBuf>, window: &mut Window, cx: &mut App) {
        let mut inner = self.0.borrow_mut();
        let unused: Vec<PathBuf> = inner.slots.keys().filter(|p| !live.contains(*p)).cloned().collect();
        for p in unused {
            if let Some(Slot::Ready(anim)) = inner.slots.remove(&p) {
                for frame in &anim.frames {
                    cx.drop_image(frame.clone(), Some(window));
                }
            }
        }
    }

    fn load(&self, path: &Path, requester: EntityId, cx: &mut App) {
        let p = path.to_path_buf();
        let inner = self.0.clone();
        let task = cx.spawn(async move |cx| {
            let decoded = cx.background_executor().spawn({
                let p = p.clone();
                async move { decode(&p) }
            });
            let slot = match decoded.await {
                Ok(anim) => Slot::Ready(Arc::new(anim)),
                Err(e) => {
                    eprintln!("Cannot split the GIF into frames: {}: {e:#}", p.display());
                    Slot::Failed
                }
            };
            let layer = {
                let mut inner = inner.borrow_mut();
                inner.slots.insert(p, slot);
                inner.layer.clone()
            };
            let _ = cx.update(|cx| {
                cx.notify(requester);
                if let Some(layer) = layer.and_then(|l| l.upgrade()) {
                    layer.update(cx, |_, cx| cx.notify());
                }
            });
        });
        self.0.borrow_mut().slots.insert(path.to_path_buf(), Slot::Loading(task));
    }
}

/// 動く GIF を描く最上層。ウィンドウ全体に重ね、記録された置き場所に今のコマを描く。クリックは受けない
pub struct GifLayer {
    gifs: Gifs,
}

impl GifLayer {
    pub fn new(gifs: Gifs, cx: &mut Context<Self>) -> Self {
        gifs.0.borrow_mut().layer = Some(cx.weak_entity());
        GifLayer { gifs }
    }
}

impl Render for GifLayer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inner = self.gifs.0.clone();
        let layer = cx.weak_entity();
        // 置き場所はページのビューの prepaint で決まるので、この層は paint で読む(子の順でページより後に描く)
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let mut inner = inner.borrow_mut();
                let elapsed = inner.start.elapsed();
                let mut next: Option<Duration> = None;
                let Inner { slots, placed, .. } = &*inner;
                for place in placed {
                    let Some(Slot::Ready(anim)) = slots.get(&place.path) else { continue };
                    let (frame, wait) = anim.at(elapsed);
                    if let Some(wait) = wait {
                        next = Some(next.map_or(wait, |n| n.min(wait)));
                    }
                    let bounds = ObjectFit::Contain.get_bounds(place.bounds, frame.size(0));
                    let radii = Corners::all(place.radius).clamp_radii_for_quad_size(bounds.size);
                    window.with_content_mask(Some(place.mask.clone()), |window| {
                        if let Err(e) = window.paint_image(bounds, radii, frame, 0, false) {
                            eprintln!("Cannot draw the GIF frame: {}: {e:#}", place.path.display());
                        }
                    });
                }
                // 次のコマの切り替わりで、この層だけを描き直させる
                inner.wake = next.map(|wait| {
                    let layer = layer.clone();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(wait).await;
                        let _ = layer.update(cx, |_, cx| cx.notify());
                    })
                });
            },
        )
        .absolute()
        .size_full()
    }
}

fn decode(path: &Path) -> anyhow::Result<Anim> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut frames = vec![];
    let mut ends_ms = vec![];
    let mut total = 0;
    for frame in GifDecoder::new(file)?.into_frames() {
        let frame = frame?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let ms = u64::from(numer) / u64::from(denom.max(1));
        total += if ms < MIN_DELAY_MS { FALLBACK_DELAY_MS } else { ms };
        ends_ms.push(total);
        frames.push(Arc::new(RenderImage::new(vec![Frame::new(to_bgra(shrink(frame.into_buffer())))])));
    }
    anyhow::ensure!(!frames.is_empty(), tr("コマがありません", "The GIF has no frames"));
    Ok(Anim { frames, ends_ms })
}

fn shrink(img: RgbaImage) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w.max(h) <= MAX_PIXELS {
        return img;
    }
    let scale = MAX_PIXELS as f64 / w.max(h) as f64;
    let (nw, nh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
    imageops::resize(&img, nw, nh, imageops::FilterType::Triangle)
}

// gpui のテクスチャは BGRA で読む(gpui 自身の GIF 読み込みと同じ変換)
fn to_bgra(mut img: RgbaImage) -> RgbaImage {
    for px in img.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    img
}
