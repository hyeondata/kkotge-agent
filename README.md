# 🦀🌸 kkotge-agent

**꽃게(kkotge)** 는 Rust 로 만든 터미널 AI 에이전트입니다.
파일을 읽고 고치고, 셸 명령을 실행하고, 할 일을 관리하고, 지난 대화를 기억하며 코드·데이터 작업을 돕습니다.

[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent) 의 구조를 참고해 Rust 로 새로 설계했습니다 (문서: [docs/](docs/README.md)).

## 특징

- **스트리밍 대화 + 도구 실행 루프**: 읽기 전용 도구는 병렬로, 쓰기 도구는 순서대로 실행
- **여러 프로바이더**: Anthropic Messages API (기본 `claude-opus-5-5`), OpenAI 호환 Chat Completions (OpenAI, OpenRouter, Ollama, 사용자 정의)
- **세션 저장과 검색**: SQLite(WAL) + FTS5 전문 검색, `--resume` 으로 이어가기
- **긴 대화 자동 압축**: 컨텍스트 창의 일정 비율을 넘으면 앞부분을 요약
- **프롬프트 캐시 친화적**: 대화 중 시스템 프롬프트를 바꾸지 않음
- **장기 메모리**: `MEMORY.md` / `USER.md` 에 모델이 스스로 기록
- **프로젝트 지침 자동 로드**: `AGENTS.md`, `CLAUDE.md`, `.kkotge.md`
- **위험 명령 승인**: `rm -rf`, `sudo`, `git push -f` 등은 실행 전에 물어봄
- **웹 도구**: `web_fetch`(URL → 읽기 좋은 텍스트, 내부망 주소 차단), `web_search`(Tavily · Brave · SearXNG)
- **순수 Rust**: 단일 실행 파일, Node.js·Python 런타임 불필요

## 설치

```bash
cargo install --path crates/kkotge-cli
```

Rust 1.95 이상이 필요합니다.

## 시작하기

```bash
kkotge config init
```

```bash
export ANTHROPIC_API_KEY=sk-ant-...
```

```bash
kkotge doctor
```

```bash
kkotge
```

인증은 다음 중 하나로 합니다.

1. `ANTHROPIC_API_KEY` 환경변수 또는 `~/.kkotge/.env` 파일
2. `ANTHROPIC_AUTH_TOKEN` (Bearer 토큰)
3. 설정 파일의 `api_key_cmd` (예: `ant auth print-credentials --access-token`): 토큰을 명령으로 받아 5분간 캐시

## 사용법

| 명령 | 설명 |
|---|---|
| `kkotge` | 대화형 REPL |
| `kkotge -q "질문"` | 한 번 실행하고 종료 (스크립트용, 완료 시 종료 코드 0) |
| `kkotge -r last` | 마지막 세션 이어가기 (ID 접두어도 가능) |
| `kkotge -p openai -m gpt-5` | 프로바이더/모델 지정 |
| `kkotge --yolo` | 위험 명령도 묻지 않고 실행 (차단 규칙은 유지) |
| `kkotge sessions list\|show\|search\|delete` | 세션 관리 |
| `kkotge config path\|show\|init` | 설정 |
| `kkotge doctor` | 설치·인증 점검 |

REPL 안에서: `/help` `/new` `/model [프로바이더:]모델` `/tools` `/history` `/resume` `/compress` `/usage` `/yolo` `/quit`.
줄 끝에 `\` 를 붙이면 여러 줄 입력, 실행 중 `Ctrl+C` 는 현재 턴만 중단합니다.

## 설정

`~/.kkotge/config.toml` (`KKOTGE_HOME` 으로 위치 변경 가능). 모든 키에 기본값이 있습니다. 예:

```toml
[model]
provider = "anthropic"
name = "claude-opus-5-5"

[providers.ollama]
# 내장 프리셋 덮어쓰기. 사용자 정의 프로바이더는 api 와 base_url 이 필요합니다.
base_url = "http://localhost:11434/v1"

[approvals]
mode = "manual"   # manual | auto | deny

[compression]
threshold = 0.5

[web]
search_backend = "auto"   # auto | tavily | brave | searxng
# searxng_url = "http://localhost:8888"
```

웹 검색은 다음 중 하나가 있어야 동작합니다 (`web_fetch` 는 설정 없이 동작):

| 백엔드 | 설정 |
|---|---|
| Tavily | `TAVILY_API_KEY` |
| Brave Search | `BRAVE_SEARCH_API_KEY` |
| SearXNG (자체 호스팅, 무료) | `[web] searxng_url`, 인스턴스에서 JSON 형식 허용 |

전체 키는 `kkotge config init` 으로 만든 파일의 주석을 보세요.

### 알아 둘 점

- **서버 측 폴백이 기본으로 켜져 있습니다** (Anthropic). 요청한 모델이 과부하면 서버가 다른 모델로 응답할 수 있고, 그때 화면에 알림이 뜹니다. 끄려면:
  ```toml
  [providers.anthropic]
  server_fallbacks = ""
  ```
- **승인 규칙은 보안 경계가 아닙니다.** 위험 명령 감지는 정규식 기반이라 우회될 수 있습니다. 신뢰할 수 없는 저장소나 입력을 다룰 때는 컨테이너·VM 안에서 실행하세요.
- terminal 도구가 실행하는 자식 프로세스에서는 API 키 환경변수를 지웁니다.
- `web_fetch` 는 기본적으로 localhost·사설망 주소를 막습니다. 내부 문서를 읽어야 하면 `[web] allow_private_hosts = true`. 단 **클라우드 메타데이터 주소**(169.254.0.0/16, `metadata.google.internal` 등)는 자격 증명이 새어 나갈 수 있어 어떤 설정으로도 열리지 않습니다.

## 구조

```
crates/
├── kkotge-core       메시지·대화 불변식·도구 스펙·이벤트
├── kkotge-config     홈 디렉터리, config.toml, .env, 프로바이더 프리셋
├── kkotge-providers  Anthropic / OpenAI 호환 스트리밍 클라이언트 (SSE)
├── kkotge-store      SQLite 세션 저장소 + FTS5
├── kkotge-tools      도구 레지스트리, 승인 게이트, 파일/터미널/todo/메모리/세션 검색
├── kkotge-agent      턴 루프, 재시도, 병렬 도구, 압축, 프롬프트 조립
└── kkotge-cli        `kkotge` 실행 파일 (REPL)
```

## 개발

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets
```

로그는 `KKOTGE_LOG=debug kkotge` 로 볼 수 있습니다.

## 로드맵

설계 문서의 단계(P0–P6) 기준으로 현재 P0–P1 (핵심 루프, 기본 도구, 세션) 과 P3 일부(웹 도구)가 끝났습니다. 다음 후보:

- MCP 클라이언트
- 서브에이전트 위임, 스킬
- 게이트웨이 (Slack/Telegram 등), 예약 작업
- ML/데이터 작업용 도구 (노트북 실행, 실험 추적 연동)
- 웹 UI 도 Rust 로 (axum 서버 + 브라우저 화면, Node.js 없이)

## 라이선스

MIT
