//! 雲端助理頁視圖組裝（Manus＋Muse）與外部連結白名單。
use serde::Serialize;

/// 雲端助理頁的官方外部連結（open_usage_page 白名單；照約定 cloud-assist.md §5、§7）
pub(crate) const LINKS: [&str; 7] = [
    "https://muse.ai",
    "https://manus.im/app",
    "https://manus.im/app#settings/developers",
    "https://claude.ai/new#settings/usage",
    "https://gemini.google.com/usage",
    "https://chatgpt.com",
    "https://instinct.com",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CloudAssistView {
    pub manus: Vec<crate::manus::ManusAccount>,
    pub muse: Vec<crate::museusage::MuseAccount>,
    pub duet: Option<crate::duetocr::DuetReading>,
    pub gemini: Option<crate::geminiocr::GeminiReading>,
}

pub(crate) fn view() -> CloudAssistView {
    CloudAssistView {
        manus: crate::manus::view(),
        muse: crate::museusage::view(),
        duet: crate::duetocr::view(),
        gemini: crate::geminiocr::view(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_https() {
        assert_eq!(LINKS.len(), 7);
        for url in LINKS {
            assert!(url.starts_with("https://"), "{url}");
        }
    }
}
