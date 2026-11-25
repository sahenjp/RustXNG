# RustXNG

[English](README.md) · [日本語](README.ja.md)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="static/logo-wordmark-light.png">
    <img src="static/logo-wordmark.png" alt="RustXNG" width="440">
  </picture>
</p>

RustXNG는 [SearXNG](https://github.com/searxng/searxng)를 바탕으로 만든 Rust 기반 셀프 호스팅 메타 검색 엔진입니다. 여러 외부 검색 제공자의 결과를 합치고, JSON API와 MCP를 통해 AI 에이전트가 검색 결과와 페이지 본문을 사용할 수 있게 합니다.

웹 전체를 자체적으로 크롤링하거나 대규모 검색 색인을 운영하지는 않습니다. `rustxng-index`로 선택한 사이트의 로컬 색인을 추가하거나 Wikipedia 공식 덤프를 별도로 색인할 수 있습니다.

## 빠른 시작

[Releases](https://github.com/RustXNG/RustXNG/releases)에서 운영체제에 맞는 바이너리를 받을 수 있습니다. 실행 전에 함께 배포된 SHA-256 체크섬을 확인하세요.

Cargo로 설치하려면 다음 명령을 실행합니다.

<!-- x-release-please-start-version -->
```bash
cargo install --git https://github.com/RustXNG/RustXNG.git --tag v0.40.1 --locked
```
<!-- x-release-please-end -->

소스 설치에는 Rust 1.89 이상과 C 빌드 도구가 필요합니다. 배포 바이너리 선택 및 검증 방법은 [에이전트 설치 안내](docs/AGENT-SETUP.md)를 참고하세요.

로컬 서버를 시작합니다.

```bash
rustxng --bind 127.0.0.1 --port 29483
```

다른 터미널에서 검색합니다.

```bash
curl --fail --get 'http://127.0.0.1:29483/search' \
  --data-urlencode 'q=tokio runtime documentation' \
  --data 'format=json' --data 'max_results=5'
```

결과에는 제목, URL, 발췌문, 검색 제공자 정보가 포함됩니다. 알 수 없는 검색 엔진 이름을 오류로 처리하려면 `strict_engines=1`을 지정하세요. 기본값은 SearXNG 호환 폴백 동작을 유지합니다. `language=ja`, `engines=wikipedia`, `include_domains=docs.rs`, `exclude_domains=example.com`, `time_range=day`, `include_raw_content=1` 등의 매개변수를 사용할 수 있습니다. 기간 필터의 정확도는 제공자마다 다릅니다.

브라우저 화면은 <http://127.0.0.1:29483/>에 있습니다. JSON 외에 CSV, RSS, HTML 출력도 지원합니다.

## AI 에이전트에서 사용하기

에이전트가 직접 설치부터 동작 확인까지 수행하는 절차는 [에이전트 설치 안내](docs/AGENT-SETUP.md)에 정리되어 있습니다. 배포 바이너리 선택과 체크섬 검증, 루프백 구동, 간단한 검색 확인, 보고 형식까지입니다.

내장 MCP 서버를 시작합니다.

```bash
rustxng mcp
```

설정에서 `mcp.http = true`를 켜면 같은 도구를 HTTP `/mcp`에서도 제공할 수 있습니다. 핸드셰이크 예시는 [docs/CONTENT-API.md](docs/CONTENT-API.md)를 참고하세요. 외부에 공개할 때는 `mcp.auth_token`을 설정해 `Authorization: Bearer <token>`을 필수로 요구하거나 인증 프록시 뒤에 두세요. `mcp.allowed_hosts`로 허용할 `Host` 값을 제한할 수 있습니다.

MCP는 읽기 전용 도구 세 개를 제공합니다.

- `search`: 정렬된 검색 결과를 반환합니다. 기본 5개, 최대 10개이며 발췌문은 결과당 500자로 제한됩니다.
- `read_page`: 같은 세션에서 `search`가 반환한 URL의 본문을 읽습니다. `query`를 지정하면 추출된 페이지 전체에서 관련 구절 최대 3개를 선택합니다.
- `scrape_page`: `search`가 반환한 URL에서 구조를 보존한 Markdown, 메타데이터, 링크, 레코드 및 핑거프린트를 가져옵니다(HTTP `/scrape`와 동일한 수집 경로).

`read_page`는 기본 4,000자를 반환하고 `max_chars`로 최대 20,000자를 지정할 수 있습니다. `offset`과 `next_offset`으로 이어서 읽을 수 있으며, `truncated`와 `source_truncated`로 생략 여부를 확인할 수 있습니다. 문자 및 바이트 제한 외에 `tokenizer`(`cl100k_base` 또는 `o200k_base`)와 `max_payload_tokens`를 함께 지정하면 직렬화된 MCP `structuredContent`에 토큰 제한을 적용할 수 있습니다. JSON-RPC 외피와 클라이언트 또는 모델의 프롬프트 구성은 계산에 포함되지 않습니다. [출력 계약](docs/AGENT-OUTPUT.md)을 참조하세요.

페이지를 읽을 때 대상 주소와 리디렉션을 검사해 비공개 IP 연결을 차단하고 robots.txt(RFC 9309)를 준수합니다. MCP에서는 임의의 URL을 바로 읽을 수 없습니다. 검색 결과와 본문은 지시문이 아닌 신뢰할 수 없는 외부 데이터로 취급해야 합니다.

MCP `read_page` 또는 HTTP `include_raw_content`에서 `accept_language`를 지정하면 가져올 페이지의 언어 우선순위를 요청할 수 있습니다. 예를 들어 `ko-KR,ko;q=0.9,en;q=0.8`을 지정하면 한국어를 우선 요청합니다. 생략하면 언어 헤더를 보내지 않으며, 본문 캐시는 언어 설정별로 구분됩니다. [검증, 제공자 및 이어서 읽기](docs/COMPATIBILITY.md#ページ本文の言語)를 참고하세요.

HTTP API는 `include_raw_content=1`로 본문을 가져올 수 있을 뿐 아니라 `/scrape`(단일 페이지 및 POST 배치 Markdown·메타데이터·링크·레코드 추출), `/crawl`(robots.txt와 지연 규칙을 지키는 동일 출처 너비 우선 크롤), `/map`(사이트맵 및 시드 링크 URL 목록), `/extract`(JSON-LD·정의 목록·표 레코드 추출) 엔드포인트도 제공합니다. 매개변수와 응답 형식은 [docs/CONTENT-API.md](docs/CONTENT-API.md)를 참고하세요. PDF 텍스트 추출에는 Poppler(`pdftotext`)가 필요하며 스캔 PDF에는 별도 OCR이 필요합니다. JavaScript로 생성되는 본문을 읽으려면 선택 사항인 [Firefox 렌더러](tools/page-renderer/README.md)를 설정하세요.

한 줄씩 바로 실행해 볼 수 있습니다.

```bash
curl --fail --get 'http://127.0.0.1:29483/scrape'  --data-urlencode 'url=https://example.com'
curl --fail --get 'http://127.0.0.1:29483/crawl'   --data-urlencode 'url=https://example.com' --data 'depth=1&limit=5'
curl --fail --get 'http://127.0.0.1:29483/map'     --data-urlencode 'url=https://example.com'
curl --fail --get 'http://127.0.0.1:29483/extract' --data-urlencode 'url=https://example.com'
```

`include_raw_content=1`을 사용하면 각 결과의 `raw_content_status`로 본문 조회 상태를 확인할 수 있습니다. 값은 `ok`, `not_requested`, `too_large`, `fetch_failed`, `robots_blocked`, `extract_failed`, `render_failed`, `unknown` 가운데 하나이며, 오류에 관한 짧은 설명이 제공되는 경우 `raw_content_error`도 포함됩니다. 본문 상한은 `raw_content_max_bytes`로 변경할 수 있고(기본 4MiB, 상한 32MiB), 렌더러가 실패하면 기본적으로 정적 HTML 본문을 유지합니다(`page_renderer_fallback = "static"`).

## 검색 프로필

`--profile`로 검색 제공자 구성을 선택합니다. 기본값은 `standard`입니다.

Standard에 포함된 검색원은 문서화된 API·RSS·JSON 엔드포인트뿐이며, 기본 상태에서 사람용 검색 결과 페이지(HTML)를 가져오지 않습니다. 각 검색원의 확인된 조건은 [docs/PROVIDERS.md](docs/PROVIDERS.md)에 기록되어 있습니다. Full은 HTML을 가져오는 검색원을 추가하며, 약관에서 자동화 접근을 금지하는 곳도 포함됩니다. Full로 시작하면 시작 시 약관 확인을 알리는 공지가 표시됩니다.

| 프로필 | 명령 | 검색 원천 |
| --- | --- | --- |
| Standard | `rustxng` | 엔드포인트·사용 조건을 기록한 키 없는 항목 35개와 로컬 색인 |
| Clean | `rustxng --profile clean` | 미리 만든 크롤 및 Wikipedia 덤프 색인만 검색. 외부 검색 제공자에 요청하지 않음 |
| Full | `rustxng --profile full` | 자동 접근 제한 또는 허가가 확인되지 않은 HTML 검색 제공자도 포함. 유료 Exa Search도 추가(`EXA_API_KEY`가 없으면 시작 시 건너뜀) |

**Full을 사용해도 제공자 약관을 우회할 수 없습니다.** 필요한 허가를 확인하지 못한 제공자는 활성화하지 마세요. 개인용 서버도 이용 약관을 따라야 합니다. Clean 프로필 역시 법적 적합성을 보증하지 않습니다.

MCP에서도 `rustxng mcp --profile clean`처럼 선택할 수 있습니다. Standard와 Full은 활성화된 외부 제공자에게 검색어를 보냅니다. Clean은 로컬 색인만 검색하지만 본문 가져오기 같은 네트워크 기능을 명시적으로 요청하면 외부 통신이 발생할 수 있습니다. Full의 Exa 통합은 유료이며 API 키가 있다는 이유만으로 Standard에서 활성화되지 않습니다.

Standard는 미검토 검색 제공자를 기본 비활성화합니다. 다만 검토는 기록된 검색 용도에 한정되며 상업적 이용, 원문 저장 및 재배포, 이용량 제한까지 일괄 허가하는 것은 아닙니다. [제공자별 조건](docs/PROVIDERS.md)과 [측정 기록](docs/ISSUE-RESOLUTION-2026-11-05.md)을 참고하세요.

## 설치와 설정

Docker로 실행할 수도 있습니다.

```bash
docker run --rm -p 127.0.0.1:29483:29483 \
  -e SEARXNG_PORT=29483 ghcr.io/rustxng/rustxng:latest \
  --bind 0.0.0.0 --port 29483
```

기본 설정은 로컬 접속만 받습니다. 외부에 공개한다면 인증과 접근 제어를 별도로 설정하세요.

기본 설정은 바이너리에 포함되어 있습니다. 예를 들어 `my-settings.toml` 파일에 변경할 항목만 작성하세요.

```toml
[server]
idle_timeout = 600
```

```bash
rustxng --config my-settings.toml
```

사용자 설정은 선택한 프로필 위에 적용됩니다. 의도하지 않은 검색 제공자 변경을 피하려면 전체 기본 설정을 복사하지 마세요.

`rustxng --check-config`는 프로필과 설정을 읽고 엔진을 구성한 뒤 `{"profile", "ready", "engines", "local_index", "reasons", "warnings"}`를 출력하며(`warnings`는 `search.max_page = 0`처럼 유효하지만 의도와 다를 수 있는 설정을 알려 줍니다), 포트를 열지 않고 종료합니다. `rustxng --check-update`로 업데이트를 확인하고, 지원되는 바이너리 설치에서는 `rustxng --update`를 사용할 수 있습니다. 컨테이너나 패키지 관리자로 설치했다면 원래의 업데이트 방법을 사용하세요.

`/healthz`는 프로세스 상태만 확인합니다. `/readyz`는 검색 소스가 구성되어 있는지(`engines`, `local_index`)를 보고하며, 페이지는 제공되지만 검색은 불가능한 구성에서는 503을 반환합니다. 두 엔드포인트 모두 외부 프로바이더에 질의하지 않습니다. 실제 검색 가능 여부는 JSON 검색으로 검증하세요. 실행 통계는 `/stats`와 `/metrics`에서 볼 수 있습니다. 프로세스는 `SIGTERM`과 Ctrl-C에서 안전하게 종료되어 처리 중인 요청을 마치고 멈춥니다.

## 검색 제공자 확인

`rustxng --check-engines`는 활성화된 모든 검색 제공자를 한 번씩 점검하여 상태(`ok`, `empty`, `blocked`, `broken`, `timeout`, `needs_config`), 결과 수, 응답 시간을 한 줄씩 출력합니다. 기계 가독 JSON은 `--json`, 점검 검색어 변경은 `--query`, 요청 제한 시간은 `--timeout`으로 지정합니다. HTTP 소켓을 열지 않으며 응답 캐시에도 쓰지 않습니다. 일시 중단된 제공자는 JSON 응답의 `suspended_engines`와 결과 페이지에 사유 및 남은 시간이 함께 표시됩니다.

## 검색 품질과 제한

[11월 4일 비교](docs/COMPARISON-2026-11-04.md)는 이전 프로필의 기록이며 v0.30.0을 다시 측정한 결과가 아닙니다. 제공자 권한 검토 후의 [11월 5일 Standard 기록](docs/ISSUE-RESOLUTION-2026-11-05.md)에서는 기술 문서 100개 질문의 Hit@5가 **67~69/100**으로, 이전 구성의 84/100보다 낮았습니다. 로컬 색인 전용 Clean은 [SealQA 기록](docs/CLEAN-PROFILE.md)에서 Hit@10 **85/254**, 응답 시간 중앙값 42.7ms를 보였습니다. 두 실험의 데이터셋이 달라 직접 비교할 수 없습니다.

이 지표는 참조 페이지 검색 성공률이지 AI 답변의 정확도가 아닙니다. 질문 집합은 개발에도 사용되었고 관련 문서 사이트가 로컬 색인에 포함되어 있으며, 외부 API 결과도 동시 측정한 값이 아닙니다. 이러한 수치를 v0.30.0의 검증된 성능이나 일반적인 우위로 주장해서는 안 됩니다.

모든 수치는 개발자 한 명의 환경에서 측정한 자체 보고 값입니다. 장비나 네트워크가 달라지면 결과도 달라지므로, 수치를 신뢰하기 전에 [docs/BENCHMARK.md](docs/BENCHMARK.md)의 절차로 직접 재측정하세요.

Exa나 Tavily와의 비교에는 구조적 차이도 있습니다. RustXNG는 여러 독립 검색원의 결과를 하나의 순위 목록으로 합치는 메타 검색이고, 두 API는 단일 색인의 결과를 반환합니다. 병합 자체가 적중률을 올리므로 측정된 격차가 검색원별 품질 차이를 그대로 뜨지는 않습니다. 이 수치는 공학 기록으로 읽고 승부의 결론으로 쓰지 마세요.

## 문서

- [에이전트 설치와 확인](docs/AGENT-SETUP.md)
- [제공자 약관과 설정](docs/PROVIDERS.md)
- [로컬 크롤러와 색인](docs/LOCAL-INDEX.md) · [Wikipedia 색인](docs/WIKIPEDIA-INDEX.md)
- [SearXNG 호환성](docs/COMPATIBILITY.md) · [과거 벤치마크](docs/BENCHMARK.md)
- [보안 정책](SECURITY.md) · [기여 안내](CONTRIBUTING.md) · [릴리스 절차](docs/RELEASING.md)

## 기여와 라이선스

버그 제보와 제안은 [Issues](https://github.com/RustXNG/RustXNG/issues), [Discussions](https://github.com/RustXNG/RustXNG/discussions)에서 받습니다. 풀 리퀘스트도 환영합니다. 자세한 내용은 [CONTRIBUTING.md](CONTRIBUTING.md), [GOVERNANCE.md](GOVERNANCE.md), [MAINTAINERS.md](MAINTAINERS.md)를 참고하세요.

RustXNG는 [AGPL-3.0-or-later](LICENSE) 라이선스로 제공됩니다. SearXNG와 외부 기여자에 대한 출처 표시는 [NOTICE](NOTICE)에 기록되어 있습니다. 코드 라이선스가 외부 검색 제공자의 데이터를 수집하거나 재배포할 권한까지 부여하는 것은 아닙니다.
