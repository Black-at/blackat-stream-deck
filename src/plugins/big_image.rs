//! Plugin « Grande image » : un appui affiche une image (ou un GIF animé) sur tout le boîtier,
//! découpée en un morceau par touche ; n'importe quel appui suivant remet tout comme avant.
//!
//! L'écran de droite peut faire partie de l'image (une 6e colonne). Les images sont découpées et
//! encodées une fois pour toutes au chargement, dans un fil à part : ensuite, afficher une image
//! ne coûte que l'envoi USB.
//!
//! GIF animés : le câble USB du boîtier met environ 0,6 s à envoyer les 15 touches (voir
//! docs/MATERIEL.md). Enchaîner les envois sans pause finit par bloquer le boîtier : on passe
//! donc à l'image suivante toutes les secondes, ce qui laisse le câble respirer entre deux.

use std::{io::BufReader, path::Path, sync::Arc};

use image::{AnimationDecoder, RgbImage, RgbaImage, codecs::gif::GifDecoder, imageops};

use crate::{
    layout::{KEY_PX, KEYS, SLOTS, encode_for_device},
    render::KeyImage,
};

/// Intervalle entre deux images d'un GIF sur le boîtier.
pub const FRAME_MS: u64 = 1000;
/// Images gardées au plus pour un GIF (40 s d'animation, ~3 Mo en mémoire).
const MAX_FRAMES: usize = 40;
/// Fichiers plus gros refusés (un GIF énorme mettrait longtemps à décoder).
const MAX_FILE_BYTES: u64 = 40 * 1024 * 1024;

/// Extensions acceptées.
pub const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "gif"];

/// Une image prête à envoyer : une case par emplacement, `None` = case non couverte
/// (l'écran de droite quand il ne fait pas partie de l'image).
pub type Frame = Vec<Option<KeyImage>>;

/// Image ou animation découpée.
pub struct Loaded {
    pub frames: Vec<Frame>,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Loaded({} image(s))", self.frames.len())
    }
}

impl Loaded {
    pub fn animated(&self) -> bool {
        self.frames.len() > 1
    }
}

/// Charge et découpe le fichier. `side` = l'écran de droite fait partie de l'image.
pub fn load(file: &str, side: bool, quality: u8) -> Result<Arc<Loaded>, String> {
    let path = Path::new(file.trim().trim_matches('"'));
    let size = std::fs::metadata(path).map_err(|_| "fichier introuvable".to_string())?.len();
    if size > MAX_FILE_BYTES {
        return Err(format!("fichier trop gros ({} Mo, 40 Mo au plus)", size / (1024 * 1024)));
    }
    let is_gif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
    let pictures = if is_gif { gif_frames(path)? } else { vec![still(path)?] };
    let frames = pictures.iter().map(|img| slice(img, side, quality)).collect();
    Ok(Arc::new(Loaded { frames }))
}

fn still(path: &Path) -> Result<RgbaImage, String> {
    image::open(path).map(|i| i.into_rgba8()).map_err(|e| format!("image illisible ({e})"))
}

/// Images du GIF prises toutes les FRAME_MS (selon la durée propre de chaque image du GIF).
fn gif_frames(path: &Path) -> Result<Vec<RgbaImage>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let decoder = GifDecoder::new(BufReader::new(file)).map_err(|e| format!("GIF illisible ({e})"))?;
    let mut out = Vec::new();
    let mut t = 0u64; // instant de début de l'image courante du GIF (ms)
    let mut next = 0u64; // prochain instant à échantillonner
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|e| format!("GIF illisible ({e})"))?;
        let (num, den) = frame.delay().numer_denom_ms();
        // Beaucoup de GIF annoncent 0 ms : les navigateurs comptent alors 100 ms.
        let delay = if num == 0 { 100 } else { (num as u64 / den.max(1) as u64).max(20) };
        let buffer = frame.into_buffer();
        while next < t + delay && out.len() < MAX_FRAMES {
            out.push(buffer.clone());
            next += FRAME_MS;
        }
        t += delay;
        if out.len() >= MAX_FRAMES {
            break;
        }
    }
    if out.is_empty() {
        return Err("GIF vide".into());
    }
    Ok(out)
}

/// Taille de l'image complète : 5 colonnes de touches (+1 pour l'écran de droite) × 3 rangées.
fn grid(side: bool) -> (u32, u32) {
    let cols = if side { 6 } else { 5 };
    (cols * KEY_PX, 3 * KEY_PX)
}

/// Remplit la grille sans déformer l'image (comme « remplir » dans Windows : les bords qui
/// dépassent sont coupés), sur fond noir pour les parties transparentes.
fn cover(img: &RgbaImage, w: u32, h: u32) -> RgbImage {
    let scale = (w as f32 / img.width() as f32).max(h as f32 / img.height() as f32);
    let (sw, sh) = ((img.width() as f32 * scale).ceil() as u32, (img.height() as f32 * scale).ceil() as u32);
    let resized = imageops::resize(img, sw.max(w), sh.max(h), imageops::FilterType::Triangle);
    let (x0, y0) = ((resized.width() - w) / 2, (resized.height() - h) / 2);
    let cropped = imageops::crop_imm(&resized, x0, y0, w, h).to_image();
    RgbImage::from_fn(w, h, |x, y| {
        let p = cropped.get_pixel(x, y).0;
        let a = p[3] as u32;
        image::Rgb([0, 1, 2].map(|i| (p[i] as u32 * a / 255) as u8))
    })
}

/// Découpe l'image en cases et les encode pour le boîtier.
fn slice(img: &RgbaImage, side: bool, quality: u8) -> Frame {
    let (w, h) = grid(side);
    let full = cover(img, w, h);
    let mut frame: Frame = vec![None; SLOTS];
    for row in 0..3u32 {
        for col in 0..(w / KEY_PX) {
            let tile = imageops::crop_imm(&full, col * KEY_PX, row * KEY_PX, KEY_PX, KEY_PX).to_image();
            let slot = if col < 5 { (row * 5 + col) as usize } else { KEYS + row as usize };
            frame[slot] = Some(encode_for_device(&tile, quality).into());
        }
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("grande-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn image_fixe_couvre_les_touches_seulement() {
        let path = temp("fond.png");
        RgbaImage::from_pixel(1920, 1080, image::Rgba([200, 30, 30, 255])).save(&path).unwrap();
        let loaded = load(&path.to_string_lossy(), false, 80).unwrap();
        assert_eq!(loaded.frames.len(), 1);
        let f = &loaded.frames[0];
        assert!(f[..KEYS].iter().all(Option::is_some));
        assert!(f[KEYS..].iter().all(Option::is_none));
        // Avec l'écran de droite : les 18 cases.
        let loaded = load(&path.to_string_lossy(), true, 80).unwrap();
        assert!(loaded.frames[0].iter().all(Option::is_some));
    }

    #[test]
    fn gif_echantillonne_toutes_les_secondes() {
        use image::{Delay, Frame as GifFrame, codecs::gif::GifEncoder};
        let path = temp("anim.gif");
        let mut enc = GifEncoder::new(std::fs::File::create(&path).unwrap());
        // 10 images de 250 ms = 2,5 s → 3 images à 0 / 1000 / 2000 ms.
        for i in 0..10u8 {
            let img = RgbaImage::from_pixel(40, 24, image::Rgba([i * 25, 0, 0, 255]));
            enc.encode_frame(GifFrame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(250, 1))).unwrap();
        }
        drop(enc);
        let loaded = load(&path.to_string_lossy(), false, 80).unwrap();
        assert_eq!(loaded.frames.len(), 3);
        assert!(loaded.animated());
    }

    #[test]
    fn erreurs_lisibles() {
        assert!(load(r"C:\nulle\part.png", false, 80).err().unwrap().contains("introuvable"));
        let path = temp("faux.png");
        std::fs::write(&path, b"pas une image").unwrap();
        assert!(load(&path.to_string_lossy(), false, 80).err().unwrap().contains("illisible"));
    }

    #[test]
    fn remplissage_sans_deformation() {
        // Image très large : on garde la hauteur, les bords gauche/droit sont coupés.
        let img = RgbaImage::from_fn(1000, 100, |x, _| image::Rgba([if x < 500 { 255 } else { 0 }, 0, 0, 255]));
        let out = cover(&img, 425, 255);
        assert_eq!(out.dimensions(), (425, 255));
        assert_eq!(out.get_pixel(0, 0).0[0], 255);
        assert_eq!(out.get_pixel(424, 0).0[0], 0);
    }
}
