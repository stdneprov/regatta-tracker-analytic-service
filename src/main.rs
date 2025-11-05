use std::io::BufReader;
use std::fs::File;
use chrono::{DateTime, Utc};
use polars::prelude::*;
use std::f64::consts::PI;
use plotters::prelude::*;
// use std::f64::consts::E;
use gpx::read;
use gpx::{Gpx, Track, TrackSegment, Time};
use std::error::Error;
use std::fmt;

fn datetime_to_millis(datetime_str: &str) -> Result<i64, chrono::ParseError> {
    let dt: DateTime<Utc> = datetime_str.parse()?;
    Ok(dt.timestamp_millis())
}

fn get_time_millis(time: Option<Time>) -> Option<i64> {
    match time {
        Some(t) => {
            match t.format() {
                Ok(s) => {
                    match datetime_to_millis(&s) {
                        Ok(m) => Some(m),
                        Err(_) => None,
                    }
                },
                Err(_) => None,
            }
        },
        None => None,
    }
}


#[derive(Debug)]
struct VisualizationError(String);

impl fmt::Display for VisualizationError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Visualization error: {}", self.0)
    }
}

impl Error for VisualizationError {}

fn format_time(total_millis: i64) -> String {
    let seconds = total_millis / 1000;
    let hours = (seconds / 3600) % 24;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    
    format!("{:02}:{:02}:{:02}", hours, minutes, secs)
}

fn visualize_velocity(time: &Vec<i64>, velocity: &Vec<f64>) -> Result<(), Box<dyn Error>> {
    if velocity.is_empty() || time.is_empty() {
        return Err(Box::new(VisualizationError("No data to visualize".to_string())));
    }
    
    if time.len() != velocity.len() {
        return Err(Box::new(VisualizationError(
            "Time and velocity vectors must have the same length".to_string()
        )));
    }

    let root = BitMapBackend::new("velocity_plot.png", (800, 600)).into_drawing_area();
    root.fill(&WHITE)?;

    let min_time = *time.iter().min().unwrap();
    let max_time = *time.iter().max().unwrap();
    let min_velocity = *velocity.iter().min_by(|a, b| a.partial_cmp(b).unwrap()).unwrap();
    let max_velocity = *velocity.iter().max_by(|a, b| a.partial_cmp(b).unwrap()).unwrap();

    let mut chart = ChartBuilder::on(&root)
        .caption("Velocity vs Time", ("sans-serif", 30).into_font())
        .margin(10)
        .x_label_area_size(40)
        .y_label_area_size(40)
        .build_cartesian_2d(min_time..max_time, min_velocity..max_velocity)?;

    chart.configure_mesh()
        .x_desc("Time")
        .y_desc("Velocity")
        .axis_desc_style(("sans-serif", 15))
        .x_label_formatter(&|x| format_time(*x as i64))
        .draw()?;

    let data_points: Vec<(i64, f64)> = time.iter().zip(velocity.iter()).map(|(&t, &v)| (t, v)).collect();

    chart.draw_series(LineSeries::new(
        data_points.iter().map(|&(t, v)| (t, v)),
        &RED,
    ))?
    .label("Velocity")
    .legend(|(x, y)| PathElement::new(vec![(x, y), (x + 20, y)], &RED));

    chart.configure_series_labels()
        .background_style(&WHITE.mix(0.8))
        .border_style(&BLACK)
        .draw()?;

    root.present()?;

    println!("Graph saved as velocity_plot.png");
    Ok(())
}
fn main() -> PolarsResult<()> {
    let earth_radius: f64 = 6371000.0;
    let file = File::open("track.gpx").unwrap();
    let reader = BufReader::new(file);

    let gpx: Gpx = read(reader).unwrap();

    let track: &Track = &gpx.tracks[0];
    let segment: &TrackSegment = &track.segments[0];
    
    let latitudes: Vec<f64> = segment.points.iter().map(|point| point.point().y()).collect();
    let longitudes: Vec<f64> = segment.points.iter().map(|point| point.point().x()).collect();
    let timestamps: Vec<Option<i64>> = segment.points.iter().map(|point| get_time_millis(point.time)).collect();
    let wind_azimuth: Vec<f64> = vec![45.0; latitudes.len()];

    let mut df = df! [
        "latitude" => latitudes,
        "longitude" => longitudes,
        "timestamps_millis" => timestamps,
        "wind_azimuth" => wind_azimuth,
    ]?
    .lazy()
    .drop_nulls(None)
    .with_columns([
        (col("latitude") * lit(PI / 180.0)).alias("latitude_rad"),
        (col("longitude") * lit(PI / 180.0)).alias("longitude_rad"),
    ])
    .with_columns([
        (col("latitude_rad").shift(lit(-1)) - col("latitude_rad")).alias("delta_latitude"),
        (col("longitude_rad").shift(lit(-1)) - col("longitude_rad")).alias("delta_longitude"),
        (((col("timestamps_millis").shift(lit(-1)) - col("timestamps_millis")) / lit(1000.0))).alias("timestamps_seconds_delta"),
    ])
    .with_columns([
        (lit(2.0) * lit(earth_radius) * (
            (
                (col("delta_latitude") / lit(2.0)).sin().pow(lit(2)) +
                col("latitude_rad").cos() * 
                col("latitude_rad").shift(lit(-1)).cos() * 
                ((col("delta_longitude") / lit(2.0)).sin().pow(lit(2))
            ).sqrt().arcsin()
        ))).alias("distance")
    ])
    .with_columns([
        (col("delta_longitude").sin().arctan2(
            col("latitude_rad").cos() * col("latitude_rad").shift(lit(-1)).tan() -
            col("latitude_rad").sin() * col("delta_longitude").cos()
        )).alias("azimuth_rad")
    ])
    .with_columns([
        (((col("azimuth_rad") * lit(180.0 / PI)) + lit(360.0)) % lit(360.0)).alias("azimuth"),
        (col("distance") / col("timestamps_seconds_delta") * lit(3.6)).alias("velocity"),
    ])
    .with_column(
        ((col("azimuth") - col("wind_azimuth")).abs()).alias("diff")
    )
    .with_column((
        when(col("diff").gt(lit(180.0)))
        .then(lit(360.0) - col("diff"))
        .otherwise(col("diff"))
        ).alias("theta")
    )
    .with_column((col("theta").cos() * col("velocity")).alias("vmg"))
    .with_column(col("theta").lt_eq(lit(45)).alias("is_tacking"))
    .with_column(
        col("is_tacking")
            .neq(col("is_tacking").shift(lit(1)))
            .fill_null(lit(true))
            .alias("state_change")
    )
    .with_column(
        when(col("state_change"))
            .then(lit(1))
            .otherwise(lit(0))
            .cum_sum(false)
            .alias("group_id")
    )
    .with_column(
        when(col("is_tacking"))
            .then(col("group_id"))
            .otherwise(lit(-1))
            .alias("tacking_period_id")
    )
    .collect()?;

    let velocity: Vec<f64> = df.column("velocity")?
        .f64()?
        .into_iter()
        .flatten()
        .collect();

    let mut time: Vec<i64> = df.column("timestamps_millis")?
        .i64()?
        .into_iter()
        .flatten()
        .collect();

    time.pop();
    // let azimuth: Vec<f64> = df.column("azimuth")?
    //     .f64()?
    //     .into_iter()
    //     .flatten()
    //     .collect();

    match visualize_velocity(&time, &velocity) {
        Ok(()) => println!("График скорости построен"),
        Err(e) => println!("Ошибка построения графика: {}", e),
    };

    // match visualize_azimuth(&time, &azimuth) {
    //     Ok(()) => println!("График азимута построен"),
    //     Err(e) => println!("Ошибка построения графика: {}", e),
    // };

    let mut file = std::fs::File::create("output.csv")?;
    CsvWriter::new(&mut file).finish(&mut df)?;

    let mut tacking_periods = df
        .lazy()
        .filter(col("tacking_period_id").neq(lit(-1)))
        .group_by([col("tacking_period_id")])
        .agg([
            col("timestamps_millis").first().alias("period_start"),
            col("timestamps_millis").last().alias("period_end"),
            col("timestamps_millis").count().alias("data_points"),
            (col("timestamps_millis").last() - col("timestamps_millis").first()).alias("duration_ms"),
            col("velocity").mean().alias("avg_velocity"),
            col("vmg").mean().alias("avg_vmg"),
            col("distance").sum().alias("total_distance"),
        ])
        .with_column(
            (col("duration_ms") / lit(1000.0)).alias("duration_sec")
        )
        .filter(col("duration_sec").gt(lit(10.0)))
        .sort(
            vec!["period_start"], 
            SortMultipleOptions::default()
        )
        .collect()?;

    let mut taking_file = std::fs::File::create("taking.csv")?;
    CsvWriter::new(&mut taking_file).finish(&mut tacking_periods)?;
    Ok(())
}