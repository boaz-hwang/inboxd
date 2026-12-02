//! Conservative native Kakao event classification, shared by storage/history.
//! Exact values: storycraft/node-kakao stable/src/chat/chat-type.ts.
//! Unknown service/feed types stay unknown; deletion offset is never masked.
pub(crate) fn native_content_kind(kind: Option<i64>) -> &'static str {
    match kind {
        Some(1 | 26) => "text",
        Some(t) if t >= 16384 => "deleted",
        Some(
            2 | 3 | 4 | 5 | 6 | 12 | 14 | 16 | 17 | 18 | 20 | 24 | 25 | 27 | 51 | 71 | 72 | 97,
        ) => "media",
        _ => "unknown",
    }
}

pub(crate) fn native_placeholder(kind: Option<i64>) -> Option<&'static str> {
    match kind {
        Some(1 | 26) => None,
        Some(2) => Some("[사진]"),
        Some(3) => Some("[동영상]"),
        Some(5) => Some("[음성]"),
        Some(18) => Some("[파일]"),
        Some(27) => Some("[사진 여러 장]"),
        t if native_content_kind(t) == "deleted" => Some("[삭제 상태 메시지: 원문 미확인]"),
        t if native_content_kind(t) == "media" => Some("[카카오 첨부/구조화 메시지: 내용 미수집]"),
        _ => Some("[카카오 메시지 형식 미확인]"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_known_structured_events_are_nontext_but_deleted_types_are_not_masked() {
        for kind in [4, 6, 12, 14, 16, 17, 20, 24, 25, 51, 71, 72, 97] {
            assert_eq!(super::native_content_kind(Some(kind)), "media");
            assert!(super::native_placeholder(Some(kind)).is_some());
            assert_eq!(super::native_content_kind(Some(kind + 16384)), "deleted");
        }
        for kind in [0, 100, 1999] {
            assert_eq!(super::native_content_kind(Some(kind)), "unknown");
        }
    }
}
