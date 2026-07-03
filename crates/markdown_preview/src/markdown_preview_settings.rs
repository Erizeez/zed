use gpui::{Pixels, px};
use settings::{MarkdownDefaultOpenMode, RegisterSetting, Settings};

/// The settings for the markdown preview.
#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub struct MarkdownPreviewSettings {
    /// The default open mode for Markdown files in panels.
    pub default_open_mode: MarkdownDefaultOpenMode,
    /// The maximum width of the rendered markdown content, or `None` to render
    /// content edge to edge.
    pub max_width: Option<Pixels>,
}

impl Settings for MarkdownPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.markdown_preview.clone().unwrap_or_default();
        let max_width = if content.limit_content_width.unwrap_or(true) {
            content.max_width.map(px)
        } else {
            None
        };
        let default_open_mode = content.default_open_mode.unwrap_or_default();
        Self {
            default_open_mode,
            max_width,
        }
    }
}
