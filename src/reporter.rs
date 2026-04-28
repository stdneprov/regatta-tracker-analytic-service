// src/reporter.rs
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use pdf_writer::types::{CidFontType, SystemInfo, UnicodeCmap};
use pdf_writer::{Content, Filter, Finish, Name, Rect, Ref, Str};
use siphasher::sip128::{Hasher128, SipHasher13};
use ttf_parser::GlyphId;
use anyhow::{Result, Context};
use image::{ImageBuffer, Rgb, ImageFormat, GenericImageView};

const SYSTEM_INFO: SystemInfo = SystemInfo {
    registry: Str(b"Adobe"),
    ordering: Str(b"Identity"),
    supplement: 0,
};
const CMAP_NAME: Name = Name(b"Custom");

/// 🎯 Генерирует PDF с кириллицей и картинкой-градиентом
pub fn generate_hello_pdf() -> Result<()> {
    // === 1. Загружаем шрифт ===
    let font_path = "./fonts/Roboto-Black.ttf";
    let font_data = fs::read(font_path)
        .with_context(|| format!("Шрифт не найден: {}", font_path))?;

    // === 2. Парсим TTF ===
    let ttf = ttf_parser::Face::parse(&font_data, 0)
        .context("Failed to parse TTF")?;

    let units_per_em = ttf.units_per_em() as f32;
    let to_font_units = |v: i16| (v as f32 / units_per_em) * 1000.0;

    // === 3. Текст с кириллицей ===
    let message = "Привет, мир!";
    let message_glyphs: Vec<u16> = message
        .chars()
        .map(|ch| ttf.glyph_index(ch).map(|g| g.0).unwrap_or(0))
        .collect();

    let mut glyph_set: BTreeMap<u16, String> = BTreeMap::new();
    for ch in message.chars() {
        if let Some(glyph) = ttf.glyph_index(ch) {
            glyph_set.entry(glyph.0).or_insert_with(|| ch.to_string());
        }
    }

    // === 4. Генерируем изображение-градиент ===
    let img_bytes = create_gradient_image(200, 150)?;
    
    // 🔍 ОТЛАДКА: сохраняем градиент в файл для ручной проверки
    fs::write("debug_gradient.png", &img_bytes)?;
    eprintln!("🎨 Gradient saved: debug_gradient.png ({} bytes)", img_bytes.len());
    eprintln!("🎨 PNG signature: {:?}", &img_bytes[..8.min(img_bytes.len())]);
    // Ожидаемая сигнатура PNG: [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]

    // === 5. Создаём PDF ===
    let mut writer = pdf_writer::Pdf::new();

    // Ссылки на объекты
    let catalog_ref = Ref::new(1);
    let page_tree_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let type0_ref = Ref::new(4);
    let cid_ref = Ref::new(5);
    let descriptor_ref = Ref::new(6);
    let cmap_ref = Ref::new(7);
    let font_file_ref = Ref::new(8);
    let content_ref = Ref::new(9);
    let image_ref = Ref::new(10);

    eprintln!("🔢 Refs: font_file_ref={:?}, image_ref={:?}", font_file_ref, image_ref);

    let font_name = Name(b"F1");

    // 🔹 Catalog
    writer.catalog(catalog_ref).pages(page_tree_ref).finish();

    // 🔹 Pages
    writer.pages(page_tree_ref).kids([page_ref]).count(1).finish();

    // 🔹 FontFile2 (шрифт)
    let compressed_font = deflate(&font_data);
    {
        let mut stream = writer.stream(font_file_ref, &compressed_font);
        stream.filter(Filter::FlateDecode);
        stream.finish();
    }

    // 🔹 FontDescriptor
    {
        let flags = pdf_writer::types::FontFlags::SERIF | pdf_writer::types::FontFlags::SYMBOLIC;
        let bbox = ttf.global_bounding_box();
        let bbox_rect = Rect::new(
            to_font_units(bbox.x_min),
            to_font_units(bbox.y_min),
            to_font_units(bbox.x_max),
            to_font_units(bbox.y_max),
        );
        let italic_angle = ttf.italic_angle().unwrap_or(0.0);
        let ascender = to_font_units(ttf.typographic_ascender().unwrap_or(ttf.ascender()));
        let descender = to_font_units(ttf.typographic_descender().unwrap_or(ttf.descender()));
        let cap_height = to_font_units(ttf.capital_height().unwrap_or(ttf.ascender()));
        let stem_v = 10.0 + 0.244 * (ttf.weight().to_number() as f32 - 50.0);

        let postscript_name = ttf.names()
            .into_iter()
            .find(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
            .and_then(|n| n.to_string())
            .unwrap_or_else(|| "CustomFont".to_string());
        let subset_tag = subset_tag(&glyph_set);
        let base_font = format!("{subset_tag}+{postscript_name}");

        let mut desc = writer.font_descriptor(descriptor_ref);
        desc.name(Name(base_font.as_bytes()))
            .flags(flags)
            .bbox(bbox_rect)
            .italic_angle(italic_angle)
            .ascent(ascender)
            .descent(descender)
            .cap_height(cap_height)
            .stem_v(stem_v)
            .font_file2(font_file_ref);
        desc.finish();
    }

    // 🔹 CIDFontType2
    {
        let postscript_name = ttf.names()
            .into_iter()
            .find(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
            .and_then(|n| n.to_string())
            .unwrap_or_else(|| "CustomFont".to_string());
        let subset_tag = subset_tag(&glyph_set);
        let base_font = format!("{subset_tag}+{postscript_name}");

        let mut cid = writer.cid_font(cid_ref);
        cid.subtype(CidFontType::Type2)
            .base_font(Name(base_font.as_bytes()))
            .system_info(SYSTEM_INFO)
            .font_descriptor(descriptor_ref)
            .default_width(0.0)
            .cid_to_gid_map_predefined(Name(b"Identity"));

        // Ширина глифов
        let num_glyphs = ttf.number_of_glyphs();
        let mut widths = vec![0.0; num_glyphs as usize];
        for &g in glyph_set.keys() {
            if let Some(advance) = ttf.glyph_hor_advance(GlyphId(g)) {
                widths[g as usize] = to_font_units(advance as i16);
            }
        }
        let mut start = 0i32;
        let mut start_width = widths[0];
        let mut width_writer = cid.widths();
        for (i, &w) in widths.iter().enumerate().skip(1) {
            if w != start_width || i == widths.len() - 1 {
                if start_width != 0.0 {
                    width_writer.same(start as u16, i as u16, start_width);
                }
                start = i as i32;
                start_width = w;
            }
        }
        width_writer.finish();
        cid.finish();
    }

    // 🔹 ToUnicode CMap
    {
        let cmap = create_cmap(&glyph_set);
        writer.cmap(cmap_ref, &cmap.finish());
    }

    // 🔹 Type0 Font
    {
        let postscript_name = ttf.names()
            .into_iter()
            .find(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
            .and_then(|n| n.to_string())
            .unwrap_or_else(|| "CustomFont".to_string());
        let subset_tag = subset_tag(&glyph_set);
        let base_font = format!("{subset_tag}+{postscript_name}");

        writer.type0_font(type0_ref)
            .base_font(Name(base_font.as_bytes()))
            .encoding_predefined(Name(b"Identity-H"))
            .descendant_font(cid_ref)
            .to_unicode(cmap_ref)
            .finish();
    }

    // 🔹 Изображение
    eprintln!("🖼️ Calling embed_image with image_ref={:?}, img_bytes={} bytes", image_ref, img_bytes.len());
    embed_image(&mut writer, image_ref, &img_bytes)?;

    // 🔹 Content Stream
    {
        let mut encoded: Vec<u8> = Vec::with_capacity(message_glyphs.len() * 2);
        for &g in &message_glyphs {
            encoded.push((g >> 8) as u8);
            encoded.push((g & 0xFF) as u8);
        }

        let mut content = Content::new();
        content.begin_text();
        content.set_font(font_name, 24.0);
        content.next_line(50.0, 750.0);
        content.show(Str(&encoded));
        content.end_text();
        
        // Изображение
        content.save_state();
        content.transform([1.5, 0.0, 0.0, 1.5, 50.0, 500.0]);
        content.x_object(Name(b"Img1"));
        content.restore_state();

        let content_data = content.finish();
        let mut stream = writer.stream(content_ref, &content_data);
        stream.finish();
    }

    // 🔹 Page
    {
        let mut page = writer.page(page_ref);
        page.media_box(Rect::new(0.0, 0.0, 595.0, 842.0));
        page.parent(page_tree_ref);
        page.contents(content_ref);
        
        {
            let mut res = page.resources();
            res.fonts().pair(font_name, type0_ref);
            res.x_objects().pair(Name(b"Img1"), image_ref);
            res.finish();
        }
        page.finish();
    }

    // 🔹 Финализация
    let buf = writer.finish();
    fs::write("hello_cyrillic.pdf", buf)?;
    println!("✅ PDF сохранён: hello_cyrillic.pdf");
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Встраивание изображения
// ─────────────────────────────────────────────────────────────────────────────

fn embed_image(writer: &mut pdf_writer::Pdf, image_ref: Ref, png_data: &[u8]) -> Result<()> {
    // 🔍 ОТЛАДКА: проверяем входные данные
    eprintln!("🖼️ embed_image: input {} bytes", png_data.len());
    eprintln!("🖼️ embed_image: PNG sig: {:?}", &png_data[..8.min(png_data.len())]);
    
    // Проверка сигнатуры PNG
    const PNG_SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if png_data.len() >= 8 && png_data[..8] != PNG_SIG {
        eprintln!("⚠️  Warning: Invalid PNG signature!");
    }
    
    let img = image::load_from_memory_with_format(png_data, ImageFormat::Png)
        .context("Failed to decode PNG")?;
    
    let (w, h) = img.dimensions();
    eprintln!("🖼️ embed_image: decoded {}x{} px, color: {:?}", w, h, img.color());
    
    let rgb = img.to_rgb8();
    let raw = rgb.as_raw().to_vec();
    eprintln!("🖼️ embed_image: raw RGB {} bytes", raw.len());
    eprintln!("🖼️ embed_image: expected {} bytes ({}*{}*3)", w * h * 3, w, h);
    
    // Проверка размера
    assert_eq!(raw.len(), (w * h * 3) as usize, "Raw data size mismatch!");
    
    // 🔹 Сжимаем данные
    let compressed = deflate(&raw);
    eprintln!("🖼️ embed_image: compressed {} -> {} bytes", raw.len(), compressed.len());

    let mut stream = writer.stream(image_ref, &compressed);
    stream.pair(Name(b"Type"), Name(b"XObject"));
    stream.pair(Name(b"Subtype"), Name(b"Image"));
    stream.pair(Name(b"Width"), w as i32);
    stream.pair(Name(b"Height"), h as i32);
    stream.pair(Name(b"ColorSpace"), Name(b"DeviceRGB"));
    stream.pair(Name(b"BitsPerComponent"), 8);
    stream.filter(Filter::FlateDecode);
    stream.finish();
    
    eprintln!("✅ embed_image: finished writing image object {:?}", image_ref);

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Генерация градиента
// ─────────────────────────────────────────────────────────────────────────────

fn create_gradient_image(width: u32, height: u32) -> Result<Vec<u8>> {
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(width, height);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        let r = ((x as f32 / width as f32) * 255.0) as u8;
        let g = ((y as f32 / height as f32) * 255.0) as u8;
        let b = 128u8;
        *pixel = Rgb([r, g, b]);
    }
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
    
    // 🔍 ОТЛАДКА: проверяем сигнатуру перед возвратом
    eprintln!("🎨 create_gradient_image: {}x{} px, {} bytes", width, height, buf.len());
    if buf.len() >= 8 {
        eprintln!("🎨 PNG sig: {:?}", &buf[..8]);
    }
    
    Ok(buf)
}

// ─────────────────────────────────────────────────────────────────────────────
// Вспомогательные функции
// ─────────────────────────────────────────────────────────────────────────────

fn deflate(data: &[u8]) -> Vec<u8> {
    const COMPRESSION_LEVEL: u8 = 6;
    miniz_oxide::deflate::compress_to_vec_zlib(data, COMPRESSION_LEVEL)
}

fn create_cmap(glyph_set: &BTreeMap<u16, String>) -> UnicodeCmap {
    let mut cmap = UnicodeCmap::new(CMAP_NAME, SYSTEM_INFO);
    for (&g, text) in glyph_set.iter() {
        if !text.is_empty() {
            cmap.pair_with_multiple(g, text.chars());
        }
    }
    cmap
}

fn subset_tag(glyphs: &BTreeMap<u16, String>) -> String {
    const LEN: usize = 6;
    const BASE: u128 = 26;
    let mut hash = hash128(glyphs);
    let mut letter = [b'A'; LEN];
    for l in letter.iter_mut() {
        *l = b'A' + (hash % BASE) as u8;
        hash /= BASE;
    }
    std::str::from_utf8(&letter).unwrap().to_string()
}

fn hash128<T: Hash + ?Sized>(value: &T) -> u128 {
    let mut state = SipHasher13::new();
    value.hash(&mut state);
    state.finish128().as_u128()
}
