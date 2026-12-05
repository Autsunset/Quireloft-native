use cpui::Bitmap;
use std::path::Path;

const MAX_BYTES: usize = 32 * 1024;
const MAX_LINES: usize = 400;

pub fn supported(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mmd") || ext.eq_ignore_ascii_case("mermaid"))
}

pub fn render(source: &str) -> Result<Bitmap, String> {
    if source.len() > MAX_BYTES || source.lines().take(MAX_LINES + 1).count() > MAX_LINES {
        return Err("Mermaid 预览最多支持 32 KiB 和 400 行。".into());
    }
    if source.trim().is_empty() {
        return Err("Mermaid 源码为空。".into());
    }
    let svg = std::panic::catch_unwind(|| -> Result<String, String> {
        let parsed = mermaid_rs_renderer::parse_mermaid_strict(source)
            .map_err(|error| format!("无法解析 Mermaid · {error}"))?;
        if parsed.graph.nodes.len() > 256
            || parsed.graph.edges.len() > 512
            || parsed.graph.sequence_participants.len() > 128
        {
            return Err("Mermaid 图中的节点、连线或参与者过多。".into());
        }
        let mut options = mermaid_rs_renderer::RenderOptions::default();
        options.theme.font_family = "sans-serif".into();
        let layout =
            mermaid_rs_renderer::compute_layout(&parsed.graph, &options.theme, &options.layout);
        Ok(mermaid_rs_renderer::render_svg(
            &layout,
            &options.theme,
            &options.layout,
        ))
    })
    .map_err(|_| "Mermaid 渲染任务已中断。".to_owned())??;
    crate::svg_view::render(&svg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_flowcharts_and_sequence_diagrams_to_native_bitmaps() {
        for input in [
            "flowchart LR\nA[开始] --> B{继续}\nB --> C[完成]",
            "sequenceDiagram\nparticipant A\nparticipant B\nA->>B: Hello\nB-->>A: OK",
        ] {
            let bitmap = render(input).unwrap();
            assert!(bitmap.size().0 > 30 && bitmap.size().1 > 20);
        }
    }

    #[test]
    fn rejects_empty_unknown_and_oversized_diagrams() {
        assert!(render("").is_err());
        assert!(render("unrecognized header\nplain text").is_err());
        assert!(render("flowchart LR\n--> B").is_err());
        assert!(render(&"A".repeat(MAX_BYTES + 1)).is_err());
    }
}
