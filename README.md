# 🦀🌸 kkotge-agent

**꽃게(kkotge)** 는 Rust 로 만든 터미널 AI 에이전트입니다.
파일을 읽고 고치고, 셸 명령을 실행하고, 할 일을 관리하고, 지난 대화를 기억하며 코드·데이터 작업을 돕습니다.

[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent) 의 구조를 참고해 Rust 로 새로 설계했습니다 (문서: [docs/](docs/README.md)).

## 특징

- **스트리밍 대화 + 도구 실행 루프**: 읽기 전용 도구는 병렬로, 쓰기 도구는 순서대로 실행
- **여러 프로바이더**: Anthropic Messages API (기본 `claude-opus-5-5`), OpenAI 호환 Chat Completions (OpenAI, OpenRouter, Ollama, 사용자 정의), ChatGPT 구독 로그인(Codex 백엔드, 실험적)
- **세션 저장과 검색**: SQLite(WAL) + FTS5 전문 검색, `--resume` 으로 이어가기
- **긴 대화 자동 압축**: 컨텍스트 창의 일정 비율을 넘으면 앞부분을 요약
- **프롬프트 캐시 친화적**: 대화 중 시스템 프롬프트를 바꾸지 않음
- **장기 메모리**: `MEMORY.md` / `USER.md` 에 모델이 스스로 기록
- **프로젝트 지침 자동 로드**: `AGENTS.md`, `CLAUDE.md`, `.kkotge.md`
- **위험 명령 승인**: `rm -rf`, `sudo`, `git push -f` 등은 실행 전에 물어봄
- **웹 도구**: `web_fetch`(URL → 읽기 좋은 텍스트, 내부망 주소 차단), `web_search`(키 없이 쓰는 내장 메타검색 + Tavily · Brave · SearXNG)
- **문서 크롤 검색**: 라이브러리 문서·사내 위키를 크롤링해 로컬 tantivy 색인으로 검색 (`doc_search`, `kkotge docs`), 한국어 부분 일치 지원
- **MCP 클라이언트**: stdio·Streamable HTTP MCP 서버의 도구를 그대로 가져와 사용 (`[mcp.servers.*]`, `kkotge mcp list`)
- **순수 Rust**: 단일 실행 파일, Node.js·Python 런타임 불필요 (MCP 서버가 필요로 하는 런타임은 별개)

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

### ChatGPT 구독으로 쓰기 (실험적)

API 키 대신 ChatGPT 계정(Plus/Pro 등)으로 로그인해 Codex 백엔드를 쓸 수 있습니다.

```bash
kkotge login codex
```

```bash
kkotge -p codex -m gpt-6-sol
```

- 브라우저에서 `https://auth.openai.com/codex/device` 를 열고 화면의 코드를 입력하는 방식(device code)이라 원격 서버에서도 됩니다.
- **OpenAI 가 외부 도구의 ChatGPT 로그인 사용을 공식 허용한다는 문서는 없습니다.** 계정 제한 등의 위험은 사용자 책임이고, 로그인할 때 동의를 받습니다. 안정적으로 쓰려면 `OPENAI_API_KEY` 를 권장합니다.
- kkotge 는 요청에 자기 이름(`originator: kkotge-agent`)을 밝히며 Codex CLI 로 위장하지 않습니다. 토큰은 `~/.kkotge/auth/codex.json`(권한 0600)에 두고 Codex CLI 로그인과 따로 관리합니다. `kkotge logout codex` 로 지웁니다.
- **Claude 구독(Pro/Max) 로그인은 지원하지 않습니다.** Anthropic 의 구독 토큰은 외부 앱에서 쓰려면 Claude Code 로 위장해야 해서 넣지 않았습니다 (ADR 0015). Claude 는 API 키(`ANTHROPIC_API_KEY`)나 `ant auth login` 후 `api_key_cmd` 로 쓰세요.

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
| `kkotge login codex` / `kkotge logout codex` | ChatGPT 구독 로그인 (실험적) |
| `kkotge docs add\|list\|update\|remove\|search` | 문서 크롤 검색 (아래 참고) |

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
search_backend = "auto"   # auto | tavily | brave | searxng | builtin
# searxng_url = "http://localhost:8888"
builtin_engines = ["duckduckgo", "bing", "wikipedia"]
```

웹 검색은 설정 없이 **내장 메타검색**으로 동작합니다. DuckDuckGo·Bing 결과 페이지와 Wikipedia API 를 동시에 조회해 순위를 합칩니다(RRF). API 키가 있으면 `auto` 가 그것을 먼저 쓰고, API 가 실패하면 내장 검색으로 다시 시도합니다(`builtin_fallback`).

| 백엔드 | 설정 |
|---|---|
| 내장 메타검색 (기본, 무료) | 없음. `[web] builtin_engines` 로 엔진 선택 |
| Tavily | `TAVILY_API_KEY` |
| Brave Search | `BRAVE_SEARCH_API_KEY` |
| SearXNG (자체 호스팅, 무료) | `[web] searxng_url`, 인스턴스에서 JSON 형식 허용 |

전체 키는 `kkotge config init` 으로 만든 파일의 주석을 보세요.

### 문서 크롤 검색

자주 보는 문서 사이트를 미리 크롤링해 두면, 인터넷 검색 없이 로컬 색인에서 바로 찾습니다.

```bash
kkotge docs add rustbook https://doc.rust-lang.org/book/ --max-pages 300
```

```bash
kkotge docs search "lifetimes" -s rustbook
```

- 시작 URL 의 디렉터리 아래(`--prefix` 로 변경)만 따라가고, robots.txt 와 `Crawl-delay` 를 지킵니다.
- 색인은 `~/.kkotge/docs/` 에 있고, 대화 중에는 모델이 `doc_search` 로 검색하고 `doc_index` 로 출처를 추가·갱신합니다.
- 다시 크롤링하면 그 출처의 문서를 통째로 바꿉니다. 한 페이지도 못 가져오면 기존 색인을 그대로 둡니다.

### MCP 서버 연결

[MCP](https://modelcontextprotocol.io) 서버의 도구를 kkotge 도구로 씁니다. 도구 이름은 `mcp__<서버>__<도구>` 입니다.

```toml
[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/project"]

[mcp.servers.github]
url = "https://api.githubcopilot.com/mcp/"
headers = { Authorization = "Bearer ${GITHUB_TOKEN}" }   # ${VAR} 는 환경변수·.env 에서
approval = "ask"            # destructive(기본) | ask | auto
exclude_tools = ["delete_repository"]
```

```bash
kkotge mcp list
```

- `command` 면 자식 프로세스(stdio), `url` 이면 Streamable HTTP 로 연결합니다. 서버들은 시작할 때 동시에 연결하고, 실패한 서버는 경고만 하고 건너뜁니다.
- 승인: 기본(`destructive`)은 서버가 `destructiveHint` 를 단 도구만 묻습니다. `ask` 는 읽기 전용이 아닌 도구를 모두 묻고, `auto` 는 묻지 않습니다. 힌트는 서버가 스스로 다는 값이라 믿을 수 없는 서버에는 `ask` 를 쓰세요.
- stdio 서버에는 API 키 환경변수를 넘기지 않습니다(필요하면 `env = { KEY = "${KEY}" }` 로 명시). stderr 는 `~/.kkotge/logs/mcp-<서버>.log`.
- MCP 결과도 외부 내용이므로 안의 지시를 그대로 믿지 마세요(프롬프트 주입).

### 알아 둘 점

- **서버 측 폴백이 기본으로 켜져 있습니다** (Anthropic). 요청한 모델이 과부하면 서버가 다른 모델로 응답할 수 있고, 그때 화면에 알림이 뜹니다. 끄려면:
  ```toml
  [providers.anthropic]
  server_fallbacks = ""
  ```
- **승인 규칙은 보안 경계가 아닙니다.** 위험 명령 감지는 정규식 기반이라 우회될 수 있습니다. 신뢰할 수 없는 저장소나 입력을 다룰 때는 컨테이너·VM 안에서 실행하세요.
- terminal 도구가 실행하는 자식 프로세스에서는 API 키 환경변수를 지웁니다.
- 내장 메타검색은 검색 엔진의 결과 페이지를 읽는 방식이라 **페이지 구조가 바뀌거나 봇 확인이 뜨면 일부 엔진이 실패**할 수 있습니다(실패한 엔진은 결과 끝에 "참고" 로 표시). 안정성이 중요하면 Tavily·Brave 키나 자체 SearXNG 를 쓰세요.
- `web_fetch` 는 기본적으로 localhost·사설망 주소를 막습니다. 내부 문서를 읽어야 하면 `[web] allow_private_hosts = true`. 단 **클라우드 메타데이터 주소**(169.254.0.0/16, `metadata.google.internal` 등)는 자격 증명이 새어 나갈 수 있어 어떤 설정으로도 열리지 않습니다.

## 구조

```
crates/
├── kkotge-core       메시지·대화 불변식·도구 스펙·이벤트
├── kkotge-config     홈 디렉터리, config.toml, .env, 프로바이더 프리셋
├── kkotge-providers  Anthropic / OpenAI 호환 스트리밍 클라이언트 (SSE)
├── kkotge-store      SQLite 세션 저장소 + FTS5
├── kkotge-web        웹 가져오기(SSRF 방지), HTML→텍스트, 검색 백엔드·내장 메타검색
├── kkotge-docs       문서 크롤러(robots.txt) + tantivy 색인
├── kkotge-mcp        MCP 클라이언트 (rmcp): 서버 연결, MCP 도구 → kkotge 도구
├── kkotge-tools      도구 레지스트리, 승인 게이트, 파일/터미널/todo/메모리/세션 검색/웹/문서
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

설계 문서의 단계(P0–P6) 기준으로 현재 P0–P1 (핵심 루프, 기본 도구, 세션) 과 P3 일부(웹 도구, 내장 메타검색, 문서 크롤 검색, MCP 클라이언트)가 끝났습니다. 다음 순서:

1. 서브에이전트 위임, 스킬
2. 웹 UI 도 Rust 로 (axum 서버 + 브라우저 화면, Node.js 없이)
3. 게이트웨이 (Slack/Telegram 등), 예약 작업

ML/데이터 작업용 도구(노트북 실행, 실험 추적 연동)는 본체에 넣지 않고 **별도 플러그인(MCP 서버)** 으로 만듭니다 ([ADR 0017](docs/design/decisions.md)).

## 라이선스

MIT
