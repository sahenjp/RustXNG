//! `/research`: staged research as one JSON report or a stream of events.
//!
//! A spent budget answers 200 with a partial report. 504 is left for a run
//! that timed out before anything was gathered.

use std::convert::Infallible;

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;

use super::AppState;
use super::extract_api::error;
use super::limiter::ClientAddr;
use crate::research::{
    CancelToken, EventSink, ResearchEvent, ResearchReport, ResearchRequest, ResearchStream,
    StopReason, StreamFormat, execute_with_progress,
};

const NDJSON: &str = "application/x-ndjson";

/// `POST /research`: the JSON form of a [`ResearchRequest`].
pub async fn research_post(
    State(state): State<AppState>,
    peer: ClientAddr,
    headers: HeaderMap,
    body: Result<Json<ResearchRequest>, JsonRejection>,
) -> Response {
    match body {
        Ok(Json(request)) => respond(&state, request, &peer, &headers).await,
        Err(rejection) => {
            // A field of the wrong type is as invalid as one out of range.
            let status = match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
                status => status,
            };
            error(status, &rejection.body_text())
        }
    }
}

/// Validates, admits and runs one request, shared by GET and POST.
pub(super) async fn respond(
    state: &AppState,
    request: ResearchRequest,
    peer: &ClientAddr,
    headers: &HeaderMap,
) -> Response {
    let options = match request.resolve(&state.settings().research) {
        Ok(options) => options,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    if let Some(response) = super::handlers::limiter_response(
        state,
        "json",
        state.limiter.check(peer.0, headers, "json"),
    ) {
        return response;
    }
    // One run fans out into many outbound requests, so concurrent runs are
    // bounded and excess callers are refused instead of queued.
    let Ok(slot) = state.research_slots.clone().try_acquire_owned() else {
        return message(
            StatusCode::TOO_MANY_REQUESTS,
            "too many concurrent research requests; retry later",
        );
    };
    if let Some(format) = stream_format(&request, headers) {
        return stream(
            ResearchStream::spawn(state.searcher.clone(), options, slot),
            format,
        );
    }
    let (report, has_progress) = execute_with_progress(
        &state.searcher,
        &options,
        CancelToken::never(),
        EventSink::none(),
    )
    .await;
    if timed_out_empty(&report, has_progress) {
        return message(
            StatusCode::GATEWAY_TIMEOUT,
            &format!(
                "research did not finish within {}s; reduce max_queries or max_sources",
                options.timeout.as_secs()
            ),
        );
    }
    Json(report).into_response()
}

fn timed_out_empty(report: &ResearchReport, has_progress: bool) -> bool {
    !has_progress && report.stop_reason.as_deref() == Some(StopReason::Timeout.as_str())
}

fn message(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// The stream the caller asked for, by `stream_format`, `stream` or `Accept`.
fn stream_format(request: &ResearchRequest, headers: &HeaderMap) -> Option<StreamFormat> {
    if request.stream_format.is_some() {
        return request.stream_format;
    }
    if request.stream {
        return Some(StreamFormat::Sse);
    }
    let formats = [
        ("application/json", None),
        ("text/event-stream", Some(StreamFormat::Sse)),
        (NDJSON, Some(StreamFormat::Ndjson)),
    ];
    let mut matches = [None; 3];
    for (order, item) in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .enumerate()
    {
        let mut parts = item.split(';');
        let (range, quality) = (
            parts.next().unwrap_or_default().trim().to_ascii_lowercase(),
            accept_quality(parts),
        );
        let Some((range_type, range_subtype)) = range.split_once('/') else {
            continue;
        };
        for (index, (media_type, _)) in formats.iter().enumerate() {
            let (media_type_top, _) = media_type.split_once('/').expect("supported media type");
            let specificity = match (range_type, range_subtype) {
                _ if range == *media_type => 2,
                (top, "*") if top == media_type_top => 1,
                ("*", "*") => 0,
                _ => continue,
            };
            if matches[index].is_none_or(|(previous, previous_quality, _)| {
                specificity > previous || (specificity == previous && quality > previous_quality)
            }) {
                matches[index] = Some((specificity, quality, order));
            }
        }
    }
    matches
        .into_iter()
        .zip(formats)
        .filter_map(|(matched, (_, format))| {
            let (_, quality, order) = matched?;
            (quality > 0.0).then_some((quality, order, format))
        })
        .reduce(|best, next| {
            if next.0 > best.0 || (next.0 == best.0 && next.1 < best.1) {
                next
            } else {
                best
            }
        })
        .and_then(|(_, _, format)| format)
}

fn accept_quality<'a>(parts: impl Iterator<Item = &'a str>) -> f32 {
    for part in parts {
        if let Some((key, value)) = part.split_once('=')
            && key.trim().eq_ignore_ascii_case("q")
        {
            return value
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|quality| (0.0..=1.0).contains(quality))
                .unwrap_or(0.0);
        }
    }
    1.0
}

fn stream(events: ResearchStream, format: StreamFormat) -> Response {
    let mut response = match format {
        StreamFormat::Sse => Sse::new(events.map(|event| {
            let frame = Event::default().event(event.kind());
            // Event data is plain JSON values, so encoding it cannot fail.
            Ok::<_, Infallible>(frame.json_data(&event).unwrap_or_default())
        }))
        .keep_alive(KeepAlive::default())
        .into_response(),
        StreamFormat::Ndjson => (
            [
                (header::CONTENT_TYPE, NDJSON),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            Body::from_stream(events.map(|event| Ok::<_, Infallible>(ndjson_line(&event)))),
        )
            .into_response(),
    };
    // Reverse proxies would otherwise hold events back until the end.
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

fn ndjson_line(event: &ResearchEvent) -> String {
    let mut line = serde_json::to_string(event).unwrap_or_default();
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_quality_selects_the_representation() {
        let mut headers = HeaderMap::new();
        let mut request = ResearchRequest::default();
        for (accept, expected) in [
            ("application/json, text/event-stream;q=0", None),
            (
                "application/x-ndjson;q=0.9, text/event-stream;q=0.5",
                Some(StreamFormat::Ndjson),
            ),
            ("text/event-stream;q=0.5, application/json", None),
            ("application/json;q=0, */*", Some(StreamFormat::Sse)),
        ] {
            headers.insert(header::ACCEPT, HeaderValue::from_static(accept));
            assert_eq!(stream_format(&request, &headers), expected);
        }
        request.stream = true;
        assert_eq!(stream_format(&request, &headers), Some(StreamFormat::Sse));
        request.stream_format = Some(StreamFormat::Ndjson);
        assert_eq!(
            stream_format(&request, &headers),
            Some(StreamFormat::Ndjson)
        );
    }

    #[test]
    fn a_timeout_uses_progress_before_trimming() {
        let report = ResearchReport {
            stop_reason: Some("timeout".into()),
            stages_completed: 2,
            ..ResearchReport::default()
        };
        assert!(timed_out_empty(&report, false));
        assert!(!timed_out_empty(&report, true));
    }
}
