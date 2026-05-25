use imageproc::rect;
use plotters::prelude::*;
use polars::prelude::*;
use std::fs;
use std::path::Path;
use anyhow::Result;
use std::ops::Range;
use plotters::style::{TextStyle, FontDesc, FontStyle};
use std::fs::File;
use std::io::{Write, BufWriter};
use image::{RgbImage, ImageFormat};
use plotters::coord::types::RangedCoordf64;

enum GraphElement {
    TriangleUp,
    TriangleDown,
    Arrow,
    Line
}

fn maneuver_color(maneuver_type: &str) -> RGBColor {
    match maneuver_type {
        "gybe" => RGBColor(255, 140, 0),
        "tack" => RGBColor(30, 144, 255),
        _ => RGBColor(128, 128, 128),
    }
}

pub fn rotate_point(
    x: f64,
    y: f64,
    angle_deg: f64,
) -> (f64, f64) {
    let a = (angle_deg).to_radians();

    let cos = a.cos();
    let sin = a.sin();

    let x_new = x * cos - y * sin;
    let y_new = x * sin + y * cos;

    (x_new, y_new)
}

pub fn arrow_shape(
    x: f64,
    y: f64,
    azimuth_deg: f64,
    length: f64,
) -> Vec<[(f64, f64); 2]> {

    let angle = -azimuth_deg;

    let tip = rotate_point(0.0, length, angle);

    let left = rotate_point(-length * 0.25, length * 0.75, angle);
    let right = rotate_point(length * 0.25, length * 0.75, angle);

    let tip = (tip.0 + x, tip.1 + y);
    let left = (left.0 + x, left.1 + y);
    let right = (right.0 + x, right.1 + y);

    vec![
        [(x, y), tip],       // стержень
        [tip, left],         // левая грань
        [tip, right],        // правая грань
    ]
}

pub fn triangle_up(cx: f64, cy: f64, r: f64) -> [(f64, f64); 3] {
    let sqrt3_2 = 3.0_f64.sqrt() / 2.0;
    
    [
        (cx, cy + r),
        (cx + r * sqrt3_2, cy - r * 0.5),
        (cx - r * sqrt3_2, cy - r * 0.5),
    ]
}

pub fn triangle_down(cx: f64, cy: f64, r: f64) -> [(f64, f64); 3] {
    let sqrt3_2 = 3.0_f64.sqrt() / 2.0;
    
    [
        (cx, cy - r),
        (cx - r * sqrt3_2, cy + r * 0.5),
        (cx + r * sqrt3_2, cy + r * 0.5),
    ]
}

fn equal_scale_ranges(
    min_lon: f64, max_lon: f64,
    min_lat: f64, max_lat: f64,
    plot_w_px: f64,
    plot_h_px: f64,
    padding: f64,
) -> (Range<f64>, Range<f64>, f64) {
    
    let center_lon = (min_lon + max_lon) / 2.0;
    let center_lat = (min_lat + max_lat) / 2.0;
    
    let mut lon_span = (max_lon - min_lon) * padding;
    let mut lat_span = (max_lat - min_lat) * padding;
    if lon_span < 1e-9 { lon_span = 0.001; }
    if lat_span < 1e-9 { lat_span = 0.001; }
    
    let upx_lon = lon_span / plot_w_px;
    let upx_lat = lat_span / plot_h_px;
    
    let target_upx = upx_lon.max(upx_lat);
    
    let final_lon = target_upx * plot_w_px;
    let final_lat = target_upx * plot_h_px;
    
    (
        (center_lon - final_lon / 2.0)..(center_lon + final_lon / 2.0),
        (center_lat - final_lat / 2.0)..(center_lat + final_lat / 2.0),
        target_upx,
    )
}

fn triangle_to_pixels(
    verts: [(f64, f64); 3],
    icon_x: i32,
    icon_y: i32,
    icon_size: u32,
) -> Vec<(i32, i32)> {
    let scale = (icon_size as f64 / 2.0) - 3.0;
    let center_x = icon_x + (icon_size / 2) as i32;
    let center_y = icon_y + (icon_size / 2) as i32;
    
    verts.iter().map(|(x, y)| {
        (
            (x * scale) as i32 + center_x,
            center_y - (y * scale) as i32,
        )
    }).collect()
}

fn point_to_pixels(
    point: (f64, f64),
    icon_x: i32,
    icon_y: i32,
    icon_size: u32,
) -> (i32, i32) {
    let scale = (icon_size as f64) - 6.0;
    let start_x = icon_x + 3;
    let start_y = icon_y + (icon_size / 2) as i32;
    
    (
        (point.0 * scale) as i32 + start_x,
        (point.1 * scale) as i32 + start_y,
    )
}

fn draw_legend<DB: DrawingBackend>(
    root: &DrawingArea<DB, plotters::coord::Shift>,
    canvas_w: u32,
    entries: Vec<(&str, ShapeStyle, GraphElement)>,
) {
    let padding = 50u32;
    let line_height = 100u32;
    let icon_size = 75u32;
    let text_offset = 125i32;
    
    let width = 500i32;
    let height = (entries.len() as u32 * line_height) as i32;
    
    let x0 = (canvas_w as i32) - (width + padding as i32);
    let y0 = padding as i32;
    let x1 = (canvas_w as i32) - (padding as i32);
    let y1 = y0 + height;
    
    let _ = root.draw(&Rectangle::new([(x0, y0), (x1, y1)], WHITE.filled()));
    let _ = root.draw(&Rectangle::new([(x0, y0), (x1, y1)], BLACK.stroke_width(1)));
    
    let text_style = TextStyle::from(
        FontDesc::new(plotters::style::FontFamily::Name("sans-serif"), 40.0, FontStyle::Normal)
    ).color(&BLACK);
    
    
    
    for (i, (text, style, element)) in entries.iter().enumerate() {
        let y = (padding + 5 + i as u32 * line_height) as i32;
        let icon_x = x0 + 5;
        
        match element {
            GraphElement::TriangleUp | GraphElement::TriangleDown => {
                let unit_verts: [(f64, f64); 3] = match element {
                    GraphElement::TriangleUp => triangle_up(0.0, 0.0, 1.0),
                    GraphElement::TriangleDown => triangle_down(0.0, 0.0, 1.0),
                    _ => unreachable!(),
                };
                
                let verts = triangle_to_pixels(unit_verts, icon_x, y, icon_size);
                let _ = root.draw(&Polygon::new(verts, (*style).filled()));
            }
            
            GraphElement::Arrow => {
                let segments_f64 = arrow_shape(0.0, 0.0, 90.0, 1.0);
                
                for seg_f64 in &segments_f64 {
                    let start = point_to_pixels(seg_f64[0], icon_x, y, icon_size);
                    let end = point_to_pixels(seg_f64[1], icon_x, y, icon_size);
                    
                    let _ = root.draw(&PathElement::new(vec![start, end], *style));
                }
            }
            
            GraphElement::Line => {
                let _ = root.draw(&PathElement::new(
                    vec![(icon_x, y + (icon_size/2) as i32), 
                         (icon_x + icon_size as i32, y + (icon_size/2) as i32)],
                    *style,
                ));
            }
        }
        
        let _ = root.draw(&Text::new(
            *text,
            (icon_x + text_offset, y + (icon_size / 2) as i32 - 3),
            text_style.clone(),
        ));
    }
}

pub fn render_base_route(
    df: &DataFrame,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
) -> anyhow::Result<Vec<u8>> {
    let lats = df.column("latitude")?.f64()?;
    let lons = df.column("longitude")?.f64()?;

    let (w, h, margin) = (2000u32, 2000u32, 20);

    let (x_range, y_range, _) = equal_scale_ranges(
        min_lon, max_lon,
        min_lat, max_lat,
        (w - 2 * margin) as f64,
        (h - 2 * margin) as f64,
        1.1,
    );

    let coords: Vec<(f64, f64)> = lats
        .iter()
        .zip(lons.iter())
        .filter_map(|(a, b)| Some((b?, a?)))
        .collect();

    let mut buffer = vec![0u8; (w * h * 3) as usize];

    {
        let root = BitMapBackend::with_buffer(&mut buffer, (w, h))
            .into_drawing_area();

        root.fill(&WHITE)?;

        let mut chart = ChartBuilder::on(&root)
            .margin(20)
            .build_cartesian_2d(x_range, y_range)?;

        chart.draw_series(LineSeries::new(
            coords.to_vec(),
            BLACK.stroke_width(3),
        ))?;

        root.present()?;
    }

    Ok(buffer)
}

pub fn render_segment_layer(
    df: &DataFrame,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    w: u32,
    h: u32,
) -> anyhow::Result<Vec<u8>> {
    let lats = df.column("latitude")?.f64()?;
    let lons = df.column("longitude")?.f64()?;

    let coords: Vec<(f64, f64)> = lats
        .iter()
        .zip(lons.iter())
        .filter_map(|(a, b)| Some((b?, a?)))
        .collect();

    let (x_range, y_range, _) = equal_scale_ranges(
        min_lon, max_lon,
        min_lat, max_lat,
        (w - 2 * 20) as f64,
        (h - 2 * 20) as f64,
        1.1,
    );


    let mut buffer = vec![0u8; (w * h * 3) as usize];

    {
        let root = BitMapBackend::with_buffer(&mut buffer, (w, h))
            .into_drawing_area();

        root.fill(&RGBColor(0, 0, 0))?;

        let mut chart = ChartBuilder::on(&root)
            .margin(20)
            .build_cartesian_2d(x_range, y_range)?;

        chart.draw_series(LineSeries::new(
            coords.to_vec(),
            WHITE.stroke_width(8),
        ))?;

        root.present()?;
    }

    Ok(buffer)
}

pub fn render_rect_layer(
    rect_min_y: f64,
    rect_max_y: f64,
    rect_min_x: f64,
    rect_max_x: f64,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    w: u32,
    h: u32,
) -> anyhow::Result<Vec<u8>> {
    let margin = 20;

    let (x_range, y_range, upx) = equal_scale_ranges(
        min_lon, max_lon,
        min_lat, max_lat,
        (w - 2 * margin) as f64,
        (h - 2 * margin) as f64,
        1.1,
    );

    let mut buffer = vec![0u8; (w * h * 3) as usize];

    {
        let root = BitMapBackend::with_buffer(&mut buffer, (w, h))
            .into_drawing_area();

        root.fill(&RGBColor(0, 0, 0))?;

        let mut chart = ChartBuilder::on(&root)
            .margin(margin)
            .build_cartesian_2d(x_range, y_range)?;

        chart.draw_series(std::iter::once(
            Rectangle::new(
                [
                    (rect_min_x - upx * 20.0, rect_min_y - upx * 20.0),
                    (rect_max_x + upx * 20.0, rect_max_y + upx * 20.0),
                ],
                WHITE.stroke_width(8),
            ),
        ))?;

        root.present()?;
    }

    Ok(buffer)
}

pub fn compose_with_mask(
    base: &[u8],
    mask: &[u8],
    w: u32,
    h: u32,
    mask_color: [u8; 3],
) -> anyhow::Result<Vec<u8>> {
    assert_eq!(base.len(), mask.len());
    assert_eq!(base.len(), (w * h * 3) as usize);

    let mut out = Vec::with_capacity(base.len());

    for i in (0..base.len()).step_by(3) {
        let mr = mask[i];
        let intensity = mr as f32 / 255.0;

        if intensity > 0.0 {
            for c in 0..3 {
                let bg = base[i + c] as f32;
                let fg = mask_color[c] as f32;

                let blended =
                    bg * (1.0 - intensity) +
                    fg * intensity;

                out.push(blended.round().clamp(0.0, 255.0) as u8);
            }
        } else {
            out.extend_from_slice(&base[i..i + 3]);
        }
    }

    Ok(out)
}

fn save_png_rgb(
    path: &str,
    w: u32,
    h: u32,
    rgb: &[u8],
) -> anyhow::Result<()> {
    if rgb.len() != (w * h * 3) as usize {
        anyhow::bail!("RGB buffer size mismatch");
    }

    let img = RgbImage::from_raw(w, h, rgb.to_vec())
        .ok_or_else(|| anyhow::anyhow!("Failed to create image buffer"))?;

    img.save_with_format(path, ImageFormat::Png)?;

    Ok(())
}

pub fn get_ranges(df: &DataFrame) -> anyhow::Result<(f64, f64, f64, f64)> {
    let lats = df.column("latitude")?.f64()?;
    let lons = df.column("longitude")?.f64()?;

    let min_lat = lats.min().unwrap(); let max_lat = lats.max().unwrap();
    let min_lon = lons.min().unwrap(); let max_lon = lons.max().unwrap();
    Ok((min_lat, max_lat, min_lon, max_lon))
}

pub fn draw_full_track(df: &DataFrame, output: &str) -> anyhow::Result<()> {
    let lats = df.column("latitude")?.f64()?;
    let lons = df.column("longitude")?.f64()?;
    let wind = df.column("wind_azimuth")?.f64()?;
    let azimuths = df.column("azimuth")?.f64()?;

    let min_lat = lats.min().unwrap(); let max_lat = lats.max().unwrap();
    let min_lon = lons.min().unwrap(); let max_lon = lons.max().unwrap();

    let (canvas_w, canvas_h, margin) = (2000, 2000, 20);
    let plot_w = (canvas_w - 2*margin) as f64;
    let plot_h = (canvas_h - 2*margin) as f64;

    let (x_range, y_range, upx) = equal_scale_ranges(
        min_lon, max_lon, min_lat, max_lat,
        plot_w, plot_h,
        1.1
    );

    let root = BitMapBackend::new(output, (canvas_w, canvas_h)).into_drawing_area();
    root.fill(&WHITE)?;

    let mut chart = ChartBuilder::on(&root)
        .margin(margin)
        .build_cartesian_2d(x_range.clone(), y_range.clone())?;
    chart.configure_mesh();

    let coords: Vec<(f64,f64)> = lats.iter().zip(lons.iter())
        .filter_map(|(a,b)| Some((b?, a?))).collect();
    chart.draw_series(LineSeries::new(coords, BLUE.stroke_width(3)))?;

    let arrow_px = 20.0;
    let arrow_len = arrow_px * upx;

    for ((lat, lon), az) in lats.iter().zip(lons.iter()).zip(wind.iter()) {
        if let (Some(lat), Some(lon), Some(az)) = (lat, lon, az) {
            for seg in arrow_shape(lon, lat, az + 180.0, arrow_len) {
                chart.draw_series(std::iter::once(
                    PathElement::new(seg, RED.stroke_width(2))
                ))?;
            }
        }
    }

    for ((lat, lon), az) in lats.iter().zip(lons.iter()).zip(azimuths.iter()) {
        if let (Some(lat), Some(lon), Some(az)) = (lat, lon, az) {
            for seg in arrow_shape(lon, lat, az, arrow_len) {
                chart.draw_series(std::iter::once(
                    PathElement::new(seg, GREEN.stroke_width(2))
                ))?;
            }
        }
    }

    draw_legend(
        &root,
        canvas_w,
        vec![
            ("Путь", BLUE.stroke_width(3), GraphElement::Line),
            ("Направление ветра", RED.stroke_width(2), GraphElement::Arrow),
            ("Курс", GREEN.stroke_width(2), GraphElement::Arrow),
        ],
    );

    root.present()?;
    Ok(())
}

fn draw_mark_circle<DB>(
    chart: &mut ChartContext<DB, Cartesian2d<RangedCoordf64, RangedCoordf64>>,
    center: (f64, f64),
    radius_m: f64,
    meters_per_pixel: f64,
    color: RGBColor,
) -> anyhow::Result<()>
where
    DB: DrawingBackend,
    DB::ErrorType: 'static,
{
    println!("({}, {})", center.0, center.1);
    let r_units = radius_m / meters_per_pixel;
    if radius_m > 0.0f64 {
        chart.draw_series(std::iter::once(
            Circle::new(
                center,
                r_units as i32,
                ShapeStyle {
                    color: color.to_rgba(),
                    filled: false,
                    stroke_width: 2,
                },
            ),
        ))?;
    }

    
    chart.draw_series(std::iter::once(
        Circle::new(
            center,
            5,
            ShapeStyle {
                color: color.to_rgba(),
                filled: true,
                stroke_width: 1,
            },
        ),
    ))?;

    Ok(())
}

pub fn draw_full_track_with_marks(
    df: &DataFrame,
    windward: (Option<(f64, f64)>, Option<f64>),
    leeward: (Option<(f64, f64)>, Option<f64>),
    output: &str,
) -> anyhow::Result<()> {
    let lats = df.column("latitude")?.f64()?;
    let lons = df.column("longitude")?.f64()?;

    let min_lat = lats.min().unwrap();
    let max_lat = lats.max().unwrap();
    let min_lon = lons.min().unwrap();
    let max_lon = lons.max().unwrap();

    let (canvas_w, canvas_h, margin) = (2000, 2000, 20);
    let plot_w = (canvas_w - 2 * margin) as f64;
    let plot_h = (canvas_h - 2 * margin) as f64;

    let (x_range, y_range, upx) = equal_scale_ranges(
        min_lon,
        max_lon,
        min_lat,
        max_lat,
        plot_w,
        plot_h,
        1.1,
    );

    let root = BitMapBackend::new(output, (canvas_w, canvas_h)).into_drawing_area();
    root.fill(&WHITE)?;

    let mut chart = ChartBuilder::on(&root)
        .margin(margin)
        .build_cartesian_2d(x_range.clone(), y_range.clone())?;

    chart.configure_mesh();

    let coords: Vec<(f64, f64)> = lats
        .iter()
        .zip(lons.iter())
        .filter_map(|(a, b)| Some((b?, a?)))
        .collect();

    chart.draw_series(LineSeries::new(coords, BLUE.stroke_width(3)))?;


    if let (Some(center), Some(radius)) = windward {
        draw_mark_circle(
            &mut chart,
            (center.1, center.0),
            radius,
            upx,
            RED,
        )?;
    }

    if let (Some(center), Some(radius)) = leeward {
        draw_mark_circle(
            &mut chart,
            (center.1, center.0),
            radius,
            upx,
            GREEN,
        )?;
    }

    draw_legend(
        &root,
        canvas_w,
        vec![
            ("Путь", BLUE.stroke_width(3), GraphElement::Line),
            ("Верхний зна", RED.stroke_width(2), GraphElement::Line),
            ("Нижний знак", GREEN.stroke_width(2), GraphElement::Line),
        ],
    );

    root.present()?;
    Ok(())
}

pub fn draw_maneuver(track: &DataFrame, output: &str) -> anyhow::Result<()> {
    let lats = track.column("latitude")?.f64()?;
    let lons = track.column("longitude")?.f64()?;
    let centers = track.column("maneuver_center")?.str()?;
    let azimuths = track.column("azimuth")?.f64()?;

    let min_lat = lats.min().unwrap(); let max_lat = lats.max().unwrap();
    let min_lon = lons.min().unwrap(); let max_lon = lons.max().unwrap();

    let (canvas_w, canvas_h, margin) = (2000, 2000, 200);
    let plot_w = (canvas_w - 2*margin) as f64;
    let plot_h = (canvas_h - 2*margin) as f64;

    let (x_range, y_range, upx) = equal_scale_ranges(
        min_lon, max_lon, min_lat, max_lat,
        plot_w, plot_h,
        1.1
    );

    let root = BitMapBackend::new(output, (canvas_w, canvas_h)).into_drawing_area();
    root.fill(&WHITE)?;

    let mut chart = ChartBuilder::on(&root)
        .margin(margin)
        .build_cartesian_2d(x_range.clone(), y_range.clone())?;
    chart.configure_mesh();

    let coords: Vec<(f64,f64)> = lats.iter().zip(lons.iter())
        .filter_map(|(a,b)| Some((b?, a?))).collect();
    chart.draw_series(LineSeries::new(coords, BLUE.stroke_width(3)))?;

    let circle_px = 60.0;
    let circle_r = circle_px * upx;
    for ((lat, lon), center) in lats.iter().zip(lons.iter()).zip(centers.iter()) {
        if let (Some(lat), Some(lon), Some(c)) = (lat, lon, center) {
            if c == "tack" || c == "gybe" {
                let verts = if c == "tack" {
                    triangle_up(lon, lat, circle_r)
                } else {
                    triangle_down(lon, lat, circle_r)
                };

                chart.draw_series(std::iter::once(
                    Polygon::new(verts, maneuver_color(c).filled())
                ))?;
            }
        }
    }

    let arrow_px = 70.0;
    let arrow_len = arrow_px * upx;

    for ((lat, lon), az) in lats.iter().zip(lons.iter()).zip(azimuths.iter()) {
        if let (Some(lat), Some(lon), Some(az)) = (lat, lon, az) {
            for seg in arrow_shape(lon, lat, az, arrow_len) {
                chart.draw_series(std::iter::once(
                    PathElement::new(seg, GREEN.stroke_width(5))
                ))?;
            }
        }
    }

    draw_wind_arrow(&root, track, upx)?;

    draw_legend(
        &root,
        canvas_w,
        vec![
            ("Путь", BLUE.stroke_width(3), GraphElement::Line),
            ("Поворот оверштаг", maneuver_color("tack").filled(), GraphElement::TriangleUp),
            ("Поворот фордевинд", maneuver_color("gybe").filled(), GraphElement::TriangleDown),
            ("Направление ветра", RED.stroke_width(5), GraphElement::Arrow),
            ("Курс", GREEN.stroke_width(5), GraphElement::Arrow),
        ],
    );

    root.present()?;
    Ok(())
}

fn draw_wind_arrow(
    root: &DrawingArea<BitMapBackend, plotters::coord::Shift>,
    track: &DataFrame,
    upx: f64,
) -> anyhow::Result<()> {
    let wind = track.column("wind_azimuth")?.f64()?;
    
    let mut sum_sin = 0.0;
    let mut sum_cos = 0.0;
    let mut count = 0;
    
    for val in wind.iter() {
        if let Some(v) = val {
            let rad = v.to_radians();
            sum_sin += rad.sin();
            sum_cos += rad.cos();
            count += 1;
        }
    }
    
    if count == 0 {
        return Ok(());
    }
    
    let avg_azimuth = (sum_sin / count as f64).atan2(sum_cos / count as f64).to_degrees();
    let avg_azimuth = if avg_azimuth < 0.0 { avg_azimuth + 360.0 } else { avg_azimuth };

    let padding = 20u32;
    let box_width = 300i32;
    let box_height = 360i32;
    
    let x0 = padding as i32;
    let y0 = padding as i32;
    let x1 = x0 + box_width;
    let y1 = y0 + box_height;
    
    let _ = root.draw(&Rectangle::new([(x0, y0), (x1, y1)], WHITE.filled()));
    let _ = root.draw(&Rectangle::new([(x0, y0), (x1, y1)], BLACK.stroke_width(1)));
    
    let title_style = TextStyle::from(
        FontDesc::new(plotters::style::FontFamily::Name("sans-serif"), 50.0, FontStyle::Normal)
    ).color(&BLACK);
    
    let center_x = (x0 + box_width / 2) as f64;
    let center_y = (y0 + box_height / 2) as f64;
    let arrow_len_px = 100.0;

    let _ = root.draw(&Text::new(
        "Ветер",
        (center_x as i32 - 50, y0 + 25),
        title_style,
    ));
    
    
    for seg_f64 in &arrow_shape(0.0, 0.0, avg_azimuth + 180.0, arrow_len_px * upx) {
        let start: (i32, i32) = (
            ((seg_f64[0].0 / upx).round() + center_x) as i32,
            ((seg_f64[0].1 / upx).round() + center_y) as i32,
        );
        let end: (i32, i32) = (
            ((seg_f64[1].0 / upx).round() + center_x) as i32,
            ((seg_f64[1].1 / upx).round() + center_y) as i32,
        );
        
        let _ = root.draw(&PathElement::new(vec![start, end], RED.stroke_width(5)));
    }
    
    let deg_style = TextStyle::from(
        FontDesc::new(plotters::style::FontFamily::Name("sans-serif"), 45.0, FontStyle::Normal)
    ).color(&BLACK);
    
    let deg_text = format!("{:.0}°", avg_azimuth);
    
    let _ = root.draw(&Text::new(
        deg_text.as_str(),
        (center_x as i32 - 20, y0 + box_height - 40),
        deg_style,
    ));
    return Ok(())
}

pub fn generate_all_plots(
    track_df: &DataFrame,
    maneuvers_df: &DataFrame,
    windward: (Option<(f64, f64)>, Option<f64>),
    leeward: (Option<(f64, f64)>, Option<f64>),
    output_dir: &Path,
) -> Result<()> {
    fs::create_dir_all(output_dir)?;

    let full_track_path = output_dir.join("full_track.png");
    draw_full_track(
        track_df,
        full_track_path.to_str().unwrap(),
    )?;

    let full_track_with_marks_path = output_dir.join("full_track_with_marks.png");
    draw_full_track_with_marks(
        track_df,
        windward,
        leeward,
        full_track_with_marks_path.to_str().unwrap(),
    )?;

    let maneuver_ids = unique_maneuver_ids(maneuvers_df)?;

    let (min_lat, max_lat, min_lon, max_lon) = get_ranges(&track_df.clone())?;
    let bg = render_base_route(&track_df.clone(), min_lat, max_lat, min_lon, max_lon)?;

    for maneuver_id in maneuver_ids {
        let segment = maneuver_track_segment(&track_df.clone(), maneuver_id)?;

        if segment.height() == 0 {
            continue;
        }

        let file_name = format!("maneuver_mini_map_{}.png", maneuver_id);
        let output_path = output_dir.join(file_name);

        let segment_image = render_segment_layer(&segment, min_lat, max_lat, min_lon, max_lon, 2000, 2000)?;
        const ORANGE: [u8; 3] = [255, 140, 0];

        const RED: [u8; 3] = [255, 0, 0];


        let (rect_min_lat, rect_max_lat, rect_min_lon, rect_max_lon) = get_ranges(&segment)?;
        // println!("rect: {}, {}, {}, {}", rect_min_lat, rect_max_lat, rect_min_lon, rect_max_lon);
        // println!("All: {}, {}, {}, {}", min_lat, max_lat, min_lon, max_lon);
        let path_with_segment = compose_with_mask(&bg.clone(), &segment_image, 2000, 2000, ORANGE)?;

        let rect_image = render_rect_layer( 
            rect_min_lat, rect_max_lat, rect_min_lon, 
            rect_max_lon, min_lat, max_lat, min_lon, max_lon,
            2000, 2000)?;

        let segment_minimap = compose_with_mask(&path_with_segment, &rect_image, 2000, 2000, RED)?;

        save_png_rgb(output_path.to_str().unwrap(), 2000, 2000, &segment_minimap)?;
        let file_name = format!("maneuver_{}.png", maneuver_id);
        let output_path = output_dir.join(file_name);
        draw_maneuver(
            &segment,
            output_path.to_str().unwrap(),
        )?;

    }

    Ok(())
}

fn unique_maneuver_ids(maneuvers_df: &DataFrame) -> PolarsResult<Vec<u32>> {
    Ok(
        maneuvers_df
            .column("maneuver_id")?
            .u32()?
            .into_no_null_iter()
            .collect()
    )
}

fn maneuver_track_segment(
    track_df: &DataFrame,
    maneuver_id: u32,
) -> PolarsResult<DataFrame> {
    track_df
        .clone()
        .lazy()
        .filter(col("maneuver_id").eq(lit(maneuver_id)))
        .collect()
}
