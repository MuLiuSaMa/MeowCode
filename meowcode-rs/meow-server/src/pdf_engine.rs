//! `pdf-extract` 驱动的 PDF 文本层引擎（Node 的 `pdfjs-dist` 对应物）。

use base64::Engine;
use meow_tool_media::{PdfDocumentLike, PdfLoader};

/// Node 的 `readPdfPageCount`：只读页数，解析失败返回 `None`（不阻塞附件提交）。
pub fn read_pdf_page_count_from_base64(data: &str) -> Option<usize> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    let pages = meow_tool_media::read_pdf_page_count(&bytes, &NativePdfLoader)?;
    (pages > 0.0).then_some(pages as usize)
}

/// 真 PDF 引擎：一次性抽出全部页文本并缓存到文档里。
#[derive(Debug, Default, Clone, Copy)]
pub struct NativePdfLoader;

impl PdfLoader for NativePdfLoader {
    fn load(&self, data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String> {
        let pages =
            pdf_extract::extract_text_from_mem_by_pages(data).map_err(|error| error.to_string())?;
        Ok(Box::new(NativePdfDocument { pages }))
    }
}

struct NativePdfDocument {
    pages: Vec<String>,
}

impl PdfDocumentLike for NativePdfDocument {
    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn page_text(&self, page: usize) -> Result<String, String> {
        Ok(page
            .checked_sub(1)
            .and_then(|index| self.pages.get(index))
            .cloned()
            .unwrap_or_default())
    }
}

/// 对齐 `src/agent/pdf.test.ts` 的 `buildPdf`：一页一行 Helvetica 文本。
#[cfg(test)]
pub(crate) fn sample_pdf(pages: &[&str]) -> Vec<u8> {
    let mut objects = vec![String::new(); 4 + pages.len() * 2];
    objects[1] = "<< /Type /Catalog /Pages 2 0 R >>".to_owned();
    let kids: Vec<String> = (0..pages.len())
        .map(|index| format!("{} 0 R", 4 + index * 2))
        .collect();
    objects[2] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        pages.len()
    );
    objects[3] = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned();
    for (index, text) in pages.iter().enumerate() {
        let content_id = 5 + index * 2;
        objects[4 + index * 2] = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
        );
        let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        objects[content_id] = format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            stream.len(),
            stream
        );
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = vec![0usize; objects.len()];
    for index in 1..objects.len() {
        offsets[index] = out.len();
        out.push_str(&format!("{index} 0 obj\n{}\nendobj\n", objects[index]));
    }
    let xref_start = out.len();
    out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len()));
    for offset in offsets.iter().skip(1) {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_start}\n%%EOF\n",
        objects.len()
    ));
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_the_text_layer_page_by_page() {
        let bytes = sample_pdf(&["Hello from the Rust PDF engine."]);
        let document = NativePdfLoader
            .load(&bytes)
            .expect("minimal PDF should parse");
        assert_eq!(document.page_count(), 1);
        let text = document.page_text(1).expect("page 1");
        assert!(
            text.contains("Hello from the Rust PDF engine."),
            "unexpected text: {text:?}"
        );
        // 越界页（含 0）回空串，不报错
        assert_eq!(document.page_text(2).unwrap(), "");
        assert_eq!(document.page_text(0).unwrap(), "");
    }

    #[test]
    fn broken_bytes_return_the_engine_error() {
        let message = NativePdfLoader
            .load(b"not a pdf at all")
            .err()
            .expect("garbage must not parse");
        assert!(!message.is_empty());
    }

    #[test]
    fn page_count_is_parsed_from_base64_and_garbage_is_none() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(sample_pdf(&["one", "two"]));
        assert_eq!(read_pdf_page_count_from_base64(&encoded), Some(2));
        assert_eq!(read_pdf_page_count_from_base64("bm90IGEgcGRm"), None);
    }
}
