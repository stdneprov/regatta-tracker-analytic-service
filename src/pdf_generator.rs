use anyhow::{Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

pub fn generate_pdf_from_html(
    html_path: impl AsRef<Path>,
    pdf_path: impl AsRef<Path>,
) -> Result<Vec<u8>> {
    let html_path = html_path.as_ref();
    let pdf_path = pdf_path.as_ref();

    let status = Command::new("wkhtmltopdf")
        .arg("--enable-local-file-access")
        .arg("--dpi")
        .arg("300")
        .arg("--image-quality")
        .arg("95")
        .arg("--print-media-type")
        .arg(html_path)
        .arg(pdf_path)
        .status()
        .context("failed to spawn wkhtmltopdf")?;

    if !status.success() {
        anyhow::bail!("wkhtmltopdf failed with status: {status}");
    }

    let pdf_bytes = fs::read(pdf_path)
        .context("failed to read generated pdf")?;

    Ok(pdf_bytes)
}
