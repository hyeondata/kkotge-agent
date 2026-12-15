# hermes-rs 설계서 (v0.1)

NousResearch `hermes-agent`(Python)를 Rust로 재구현하기 위한 설계 문서.

- 기준 커밋: `f0561fc0305c99ddbff360f420807736367b9f50` (2026-12-14, main)
- 원본 라이선스: MIT → 포팅·재배포 가능. 파생 부분에는 원본 저작권 고지(LICENSE)를 유지해야 한다.
- `hermes-rs`는 가칭이다. "Hermes" 이름·로고는 Nous Research의 브랜드이므로 공개 배포 시에는 별도 이름을 권장한다.

> **상태 (2026-12-15):** 이 문서는 착수 전에 쓴 **최초 포팅 계획**이다. 이후 프로젝트 이름은 `kkotge-agent` 로 정해졌고,
> 24개 크레이트 계획은 우선 7개 크레이트로 줄여 구현했다. 실제 구현 구조는 [architecture.md](architecture.md),
> 계획과 달라진 결정은 [decisions.md](decisions.md), 진행 기록은 [../updates/](../updates/) 를 본다.

---

## 1. 원본 실측과 그 의미

| 영역 | Python LOC (테스트 제외) | 비고 |
|---|---|---|
| `hermes_cli/` | 382k | 약 40%가 update·migration·PM·OS별 서비스 중복 |
| `agent/` | 187k | 턴 루프, 압축, 프로바이더 어댑터, 서브에이전트 |
| `gateway/` | 158k | 메시징 게이트웨이 런타임 |
| `tools/` | 88k | 도구 레지스트리, MCP 14.6k, 파일 도구 10k |
| `plugins/` | 82k | 플랫폼 어댑터 62k (telegram 15k, discord 10k, slack 9k) |
| `persistence/` | 58k | 저장소 포트 + SQLite 백엔드 (스키마 v35) |
| `tui_gateway/` | 57k | JSON-RPC 서버 (메서드 271개) |
| `cron/`, `pm/`, `terminal_backends/`, `speech/`, `approval/` | 24k / 20k / 19k / 14k / 11k | |
| 그 외 (scripts, evals, acp, browser 등) | 약 150k | |
| **합계** | **약 125만** | 테스트는 별도로 206만 줄 (파일 9,479개) |
| TypeScript (`apps/`, `ui-tui/`, `web/`) | 약 170만 | Electron 데스크톱, Ink TUI, 웹 대시보드, 문서 사이트 |

설계에 직접 영향을 주는 사실:

1. **전체를 한 번에 옮길 수 있는 크기가 아니다.** 단계별로 "동작하는 제품"이 나오도록 쪼개야 한다(§9).
2. **단일 바이너리가 되면 사라지는 코드가 많다.** `pm/`(uv 래퍼, venv, extras), `hermes update`의 대부분(24k), 구버전 호환 shim, 지연 import 장치는 포팅 대상이 아니다.
3. **원본 코어는 동기 스레드 기반이고 가장자리만 asyncio다.** 인터럽트는 워커 스레드를 버리는 방식이다. Rust에서는 tokio로 통일하고 취소 토큰으로 바꾼다.
4. **원본은 mixin 14개가 붙은 god-object(`AIAgent`)와 contextvar, 프로세스 전역 상태에 의존한다.** 구조를 그대로 옮기지 않고 명시적 상태 구조체와 트레이트로 재설계한다.
5. **서드파티 플러그인은 전부 Python이다**(카탈로그 3,068개). 원본에 이미 플러그인을 별도 호스트 프로세스에 띄우고 JSON 프레임으로 통신하는 격리 모드가 있다. 이 방식을 표준 경로로 삼으면 Python 플러그인을 계속 쓸 수 있다.
6. **프론트엔드는 JSON-RPC 계약으로 분리돼 있다.** 계약(OpenRPC + 생성된 TS 타입)을 Rust에서 구현하면 기존 TUI·데스크톱·웹을 재작성 없이 붙일 수 있다.
7. **일부 도구는 Python 런타임이 본질적으로 필요하다.** `execute_code`(모델이 Python 스크립트를 작성)와 `browser_exec`(browser-harness)가 그렇다. 호스트에 Python이 있을 때만 켜지는 게이트 도구로 둔다.
8. **재사용 가능한 스펙이 저장소에 있다.** `tests/contracts/`(저장소 계약 + 인메모리 참조 구현), `tests/fixtures/prompt_surface/`(시스템 프롬프트 골든 약 35개), `tests/fixtures/provider_wire_snapshot*.json`(프로바이더별 요청 본문), `tests/conformance/vectors/*.json`(플랫폼별 마크다운 렌더). 이를 Rust 쪽 적합성 테스트의 입력으로 쓴다.

---

## 2. 목표와 비목표

**목표**

- 에이전트 코어, 도구, CLI, 게이트웨이, 크론을 포함하는 단일 정적 바이너리 `hermes`.
- 사용자 자산 호환: `config.yaml`, `.env`, `SOUL.md`, `memories/`, `skills/`(SKILL.md), `cron/jobs.json` 형식을 그대로 읽는다.
- 원본의 두 불변식을 타입 수준에서 지킨다.
  - 대화 중 시스템 프롬프트와 도구 목록은 바이트 단위로 고정이고, 압축만이 유일한 예외다.
  - 코어는 좁게 유지하고 기능은 플러그인, 스킬, MCP로 확장한다.
- 프로바이더 요청 본문과 시스템 프롬프트가 원본 골든 픽스처와 일치한다.

**비목표 (포팅하지 않음)**

- `pm/`, venv·extras 설치, git 기반 업데이트, 구 업데이터 호환 계층.
- Python 호환 shim, 지연 forward, 테스트용 monkeypatch 이음새.
- TypeScript 앱의 Rust 재작성. 계약을 맞춰 재사용한다.
- `evals/`, `batch_runner.py`, `trajectory_compressor.py` 같은 연구용 도구는 마지막 단계로 미룬다.
- 펫, 업적, 온보딩 투어 등 데스크톱 전용 부가 기능.

---

## 3. 핵심 아키텍처 결정

| # | 결정 | 근거 |
|---|---|---|
| D1 | **tokio 단일 런타임.** 턴 루프, 도구, 게이트웨이 모두 async. 블로킹 작업은 `spawn_blocking`. | 원본의 sync/async 브리지(`run_async`, loop guard)가 통째로 불필요해진다. |
| D2 | **인터럽트는 `CancellationToken` 계층.** 세션 → 턴 → 도구 호출 순으로 자식 토큰. | 원본은 스레드를 버리지만 Rust는 future를 drop하면 HTTP와 자식 프로세스가 정리된다. |
| D3 | **스코프는 명시적 인자.** `Scope`(프로필 홈, 시크릿, 터미널 정책)를 `Arc`로 전달하고 task-local은 쓰지 않는다. | 원본은 contextvar 누락으로 인한 프로필 누수를 린트 규칙 6개로 막는다. 인자로 넘기면 컴파일러가 막아 준다. |
| D4 | **턴 루프는 `TurnState` 구조체 + 단계 enum 상태 기계.** | 원본의 `inspect.signature` 인자 주입과 `agent._x` 임의 속성 수백 개를 대체한다. |
| D5 | **대화 이력은 불변 접두 + 추가 전용.** `Conversation`은 `push`와 `compress()`만 공개한다. | 프롬프트 캐시 불변식을 API로 강제한다. |
| D6 | **도구 등록은 명시적 빌드 함수.** import 시점 전역 등록을 없애고 `ToolRegistry`는 세션 시작 시 한 번 확정한다. | 등록 순서 의존과 전역 `_last_resolved_tool_names`를 제거한다. |
| D7 | **확장은 3계층.** 내장 Rust(cargo feature), 프로세스 외 플러그인 호스트(JSON 프레임), MCP. | 기존 Python 플러그인을 유지하면서 코어는 정적으로 링크한다. |
| D8 | **저장소는 자체 SQLite 스키마 + 가져오기 명령.** 원본 `state.db`를 직접 공유하지 않는다. | 원본 스키마는 v35이고 계속 바뀐다. 같은 파일을 두 구현이 쓰면 손상 위험이 크다. |
| D9 | **프론트엔드는 gateway JSON-RPC 계약 구현으로 재사용.** | 271개 메서드 중 핵심 그룹부터 구현하고 나머지는 "미지원" 응답을 준다. |
| D10 | **기본 홈은 `~/.hermes-rs`,** `HERMES_HOME`로 재지정. `hermes import --from ~/.hermes`로 이관. | 원본과 병행 설치해도 서로의 상태를 건드리지 않는다. |

D8과 D10은 "원본을 대체하는 드롭인"이 목표라면 달라진다. §11의 결정 사항 참고.

---

## 4. 워크스페이스 구조

```
hermes-rs/
├── Cargo.toml                    # workspace
├── crates/
│   ├── hermes-types/             # 메시지, 도구 호출, 사용량, 오류 분류, ID 타입 (의존성 최소)
│   ├── hermes-scope/             # Scope, ProfileHome, SecretStore, 경로 규칙
│   ├── hermes-config/            # config.yaml 스키마, 기본값, 마이그레이션, .env, 프로필
│   ├── hermes-platform/          # 호스트 사실(OS, arch, WSL, Termux), 실행 파일 탐색
│   ├── hermes-store/             # 저장소 트레이트 + 계약 테스트 킷
│   ├── hermes-store-sqlite/      # rusqlite 백엔드 (WAL, FTS5, 마이그레이션)
│   ├── hermes-providers/         # Transport(api_mode별), ProviderProfile 레지스트리, 인증, 자격 풀
│   ├── hermes-agent/             # 턴 루프, 프롬프트 조립, 압축, 캐시 브레이크포인트, 예산, 재시도
│   ├── hermes-tools/             # Tool 트레이트, 레지스트리, 툴셋, 결과 예산, tool_search
│   ├── hermes-tools-builtin/     # 파일, 터미널, 웹, 비전, todo, memory, 스킬, clarify, cron 도구
│   ├── hermes-terminal/          # Environment 트레이트, local/docker/ssh, 프로세스 레지스트리, PTY
│   ├── hermes-approval/          # 위험 명령 탐지, 승인 게이트, 허용 목록, 레닥션
│   ├── hermes-mcp/               # MCP 클라이언트 (stdio, streamable HTTP, SSE, OAuth)
│   ├── hermes-skills/            # SKILL.md 파서, 탐색, 인덱스, 허브, 가드, 큐레이터
│   ├── hermes-memory/            # MemoryProvider 트레이트, 내장 MEMORY.md/USER.md, 세션 검색
│   ├── hermes-subagents/         # 위임, 배치/백그라운드, 워크트리 격리
│   ├── hermes-plugin-host/       # 플러그인 와이어 프로토콜, 훅 버스, Python 호스트 구동
│   ├── hermes-gateway/           # 러너, 세션 키, 가드, 스트리밍 소비자, 전달 원장, 제어 소켓
│   ├── hermes-platforms/         # PlatformAdapter 트레이트 + 어댑터별 feature
│   ├── hermes-cron/              # jobs.json, 스케줄 파서, 틱 루프, 전달
│   ├── hermes-rpc/               # gateway JSON-RPC 계약 (WS + stdio), 타입 생성
│   ├── hermes-api-server/        # OpenAI 호환 /v1/*, 웹훅 인그레스
│   ├── hermes-acp/               # 에디터용 ACP 서버 (stdio)
│   └── hermes-cli/               # clap 서브커맨드, 슬래시 레지스트리, REPL, doctor, setup
├── conformance/                  # 원본 픽스처를 입력으로 쓰는 적합성 테스트
├── xtask/                        # 픽스처 동기화, 계약 타입 생성
└── assets/                       # 기본 SOUL.md, 번들 스킬, 로케일 YAML
```

의존 방향은 아래에서 위로 한 방향이다: `types → scope → config/platform → store/providers/terminal/approval → tools → agent → subagents/skills/memory → gateway/cron/rpc → cli`. 플러그인은 `hermes-plugin-host`가 공개하는 타입만 본다(원본의 `plugin_api.json` 경계 린트를 크레이트 가시성으로 대체).

---

## 5. 코어 타입과 트레이트

### 5.1 메시지 모델 (`hermes-types`)

원본의 정본은 OpenAI chat 형식 dict다. Rust에서는 같은 직렬화 형태를 유지하는 타입으로 둔다.

```rust
pub enum Message {
    System { content: String },
    User { content: Content },
    Assistant {
        content: Option<Content>,
        tool_calls: Vec<ToolCall>,
        reasoning: Option<String>,
        reasoning_details: Vec<serde_json::Value>, // 프로바이더 불투명 레코드, 그대로 왕복
        finish_reason: Option<FinishReason>,
        carriers: ProviderCarriers,                // 예: Gemini thought_signature
    },
    Tool { tool_call_id: ToolCallId, content: Content },
}

pub enum Content { Text(String), Parts(Vec<Part>) }   // Part: Text | ImageUrl | ...
pub struct ToolCall { pub id: ToolCallId, pub name: String, pub arguments: String, pub provider_data: Option<serde_json::Value> }
```

`Conversation`이 지키는 불변식:

- 역할 교대가 엄격하다. 예외는 `/steer` 하나(`assistant(tool_calls) → tool → user`).
- `tool_calls`와 그 결과는 한 묶음이며 압축 경계가 묶음을 가르지 않는다.
- 대화 도중 주입되는 내용(메모리 프리페치, 스킬 명령, 하위 디렉터리 AGENTS.md 힌트)은 user 메시지나 tool 결과에만 실린다.
- 시스템 프롬프트는 세션과 함께 저장되고 복원 시 바이트 일치를 검사한다.

### 5.2 프로바이더 (`hermes-providers`)

```rust
#[async_trait]
pub trait Transport: Send + Sync {
    fn api_mode(&self) -> ApiMode;
    fn build_request(&self, req: &ModelRequest, profile: &ProviderProfile) -> Result<HttpRequest>;
    fn parse_stream(&self, bytes: ByteStream) -> BoxStream<'static, Result<StreamEvent>>;
    fn normalize(&self, raw: RawResponse) -> Result<NormalizedResponse>;
    fn cache_stats(&self, usage: &serde_json::Value) -> CacheStats;
}

pub enum ApiMode { ChatCompletions, AnthropicMessages, CodexResponses, BedrockConverse, ExternalProcess }
```

- `ProviderProfile`은 데이터(이름, base_url, 인증 방식, 모델 별칭, 기본 헤더, 캐시 TTL 상한 등)와 `ProviderHooks` 트레이트(메시지 전처리, extra body, 오류 분류, 모델 목록 조회)로 나눈다. 원본의 번들 프로바이더 약 37개 중 대부분은 데이터만 다르므로 **TOML 선언 파일**로 내장하고, 훅이 필요한 것만 Rust 코드로 쓴다.
- 인증: API 키, OAuth 디바이스 코드, PKCE, AWS SDK, Vertex, 외부 프로세스. 저장은 `auth.json` + 파일 잠금.
- `CredentialPool`: 라운드로빈·랜덤·최소 사용 전략, 모델별 쿨다운.
- 컨텍스트 길이 해석: 설정 재정의 → 영구 캐시 → 엔드포인트 `/models` → models.dev/OpenRouter 카탈로그 → 내장 기본값 → 256K 폴백 (원본 10단계 체인을 그대로 따른다).
- 보조 모델: 작업별(`compression`, `vision`, `title`, `session_search`, `curator` 등) 라우팅을 `AuxRouter`로 묶는다. 원본에서 8.1k 줄인 이 영역은 "프로바이더 호출을 한 번 더 감싼 것"으로 단순화한다.

### 5.3 턴 루프 (`hermes-agent`)

```rust
pub struct Agent { cfg: Arc<AgentConfig>, scope: Arc<Scope>, providers: Arc<ProviderSet>,
                   tools: Arc<ToolRegistry>, store: Arc<dyn Store>, hooks: Arc<HookBus>, /* ... */ }

impl Agent {
    pub async fn run_turn(&self, session: &mut Session, input: UserInput,
                          events: EventSink, cancel: CancellationToken) -> Result<TurnOutcome>;
}

enum Phase { Setup, PrepareIteration, AssembleRequest, PreflightGate, CallModel,
             CheckResponse, ToolRound, FinalResponse, Finalize }
```

단계별 책임(원본 `agent/turn_*.py`와 1:1 대응):

1. **Setup** — 턴 리스 획득, 시스템 프롬프트 복원 또는 생성, 사전 압축, 메모리 프리페치, `pre_llm_call` 훅.
2. **PrepareIteration** — 인터럽트 확인, `IterationBudget` 소비(`execute_code`는 환급).
3. **AssembleRequest / PreflightGate** — 캐시 브레이크포인트 4개 배치(정적 시스템 접두, 시스템 프롬프트 끝, 마지막 메시지 2개), 오버플로 검사.
4. **CallModel** — 스트리밍 호출. 정체 스트림 타임아웃, 서킷 브레이커, 재시도 상한, `ErrorClass`에 따른 폴백 모델 전환과 자격 회전.
5. **ToolRound** — 배치 계획기가 병렬 안전 도구 허용 목록, 절대 병렬 금지 도구, 파일 경로 겹침 예약으로 세그먼트를 나눈다. 세그먼트 내부는 `JoinSet`으로 최대 8개 동시 실행, 배치 기한 적용.
6. **Finalize** — 사용량 기록, 저장, 메모리 동기화, 백그라운드 리뷰 예약.

`EventSink`는 `mpsc` 채널이다. CLI, 게이트웨이, RPC, ACP가 모두 같은 `AgentEvent`(델타, 도구 시작/종료, 승인 요청, 상태)를 구독한다.

### 5.4 시스템 프롬프트와 압축

- 조립 순서는 `stable → context → volatile` 3계층이다.
  - stable: SOUL.md 정체성, 도구·모델 지침.
  - context: 호출자 시스템 메시지, `.hermes.md`/AGENTS.md/CLAUDE.md/`.cursorrules`, git 스냅샷, 플랫폼 힌트.
  - volatile: 스킬 인덱스, MEMORY.md/USER.md 스냅샷, 외부 메모리 블록, 타임스탬프·모델 줄, 런타임 환경 블록.
- 출력은 `tests/fixtures/prompt_surface/`의 골든과 바이트 비교한다.
- 압축: 컨텍스트 창의 50%에서 발동(모델별 재정의). 알고리즘은 4단계.
  1. 꼬리 밖의 200자 초과 도구 결과를 LLM 없이 가지치기.
  2. 머리(시스템 + 첫 교환)와 토큰 예산 꼬리(창의 20% 상한)를 보호하는 경계 선택.
  3. 보조 모델로 구조화 요약 생성(Goal / Constraints / Progress / Decisions / Files / Next Steps / Critical Context). 실패하면 결정적 폴백 요약.
  4. 재조립. 세션 ID는 유지된다.
- `ContextEngine` 트레이트로 교체 가능하게 둔다. Responses/Codex의 네이티브 컴팩션은 그 구현 중 하나다.

### 5.5 도구 (`hermes-tools`)

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;                         // name, toolset, JSON Schema, 결과 상한, 타임아웃
    fn available(&self, scope: &Scope) -> Availability;  // 원본 check_fn
    async fn call(&self, args: serde_json::Value, cx: ToolCx<'_>) -> ToolResult;
}

pub struct ToolCx<'a> { pub scope: &'a Scope, pub session: &'a SessionHandle, pub env: &'a dyn Environment,
                        pub approval: &'a ApprovalGate, pub cancel: CancellationToken, pub events: &'a EventSink }
pub enum ToolOutput { Json(serde_json::Value), Multimodal { parts: Vec<Part>, text_summary: String } }
```

- 호출 경로: 미들웨어 → pre 훅 → 인자 검증·보정 → 승인 → 디스패치 → `transform_tool_result` 훅 → post 훅 → 결과 예산.
- 결과 예산: 결과당 100K자, 턴당 200K자(컨텍스트 창의 15% / 30%로 스케일). 초과분은 `cache/spillover/`에 저장하고 미리보기로 대체한다.
- 툴셋: `{description, tools, includes}` 재귀 해석, 플랫폼 번들 `hermes-<platform>`.
- 에이전트 상태가 필요한 도구(todo, memory, clarify, delegate_task, session_search)는 원본처럼 별도 인라인 테이블을 두지 않고 `ToolCx`로 필요한 핸들을 받는다.
- `tool_search` / `tool_describe` / `tool_call` 브리지: MCP·플러그인 도구를 BM25 인덱스 뒤로 숨겨 프롬프트 표면을 줄인다.

1차 내장 도구: `terminal`, `process_manage`, `read_file`, `write_file`, `patch`(V4A + 퍼지 매칭), `search_files`(grep 크레이트 내장, 외부 ripgrep 불필요), `web_search`, `web_extract`, `vision_analyze`, `todo_list`, `memory`, `session_search`, `clarify`, `skills_list`, `skill_view`, `skill_manage`, `delegate_task`, `cronjob_manage`.
2차: `image_generate`, `text_to_speech`, `execute_code`, `browser_*`, kanban 계열, `computer_use`.

### 5.6 터미널 환경 (`hermes-terminal`)

```rust
#[async_trait]
pub trait Environment: Send + Sync {
    async fn run(&self, cmd: &ShellCommand, cancel: CancellationToken) -> Result<ProcessHandle>;
    async fn fetch_file(&self, path: &str) -> Result<Bytes>;
    fn caps(&self) -> EnvCaps;        // is_local, uses_host_filesystem, stdin_mode
    async fn cleanup(&self) -> Result<()>;
}
```

- 원본 모델을 유지한다: 명령마다 새 `bash -c`, 세션 스냅샷(env·함수·alias) 재적용, 마커로 cwd 추적.
- 백엔드 순서: local → docker → ssh → (modal, daytona, vercel은 REST 클라이언트로 후순위).
- `ProcessRegistry`: 백그라운드 프로세스, 200KB 롤링 버퍼, poll/wait/kill, 체크포인트. PTY는 `portable-pty`.
- 파일 도구는 `uses_host_filesystem`이면 프로세스 내 I/O, 아니면 `Environment`를 통한 셸 명령.

### 5.7 승인과 안전 (`hermes-approval`)

- 위험 명령 탐지: 원본 `approval/detection/patterns.py`의 정규식 표(1.9k 줄)와 셸 렉서를 옮긴다. Python 정규식의 lookaround가 쓰이므로 `fancy-regex`를 쓰고 패턴마다 원본 테스트 케이스를 가져와 검증한다.
- 모드: `manual | smart | off`, 세션 단위 `/yolo`, 영구 허용 목록, `approvals.deny`와 hardline은 어떤 모드에서도 차단. 무인 실행(cron)은 기본 거부.
- 승인 표면: `ApprovalTransport` 트레이트. CLI 패널, 게이트웨이 `/approve`·`/deny`, RPC 서버 요청, ACP 권한 요청이 각각 구현한다.
- 레닥션: 로그와 도구 출력에 대한 정확 값 스크러버 + 패턴.
- 이 계층은 보안상 가장 민감하다. 탐지 표를 임의로 줄이지 않고 원본과의 차이를 문서화한다.

### 5.8 저장소 (`hermes-store`)

```rust
pub trait Store: Send + Sync {
    fn sessions(&self) -> &dyn SessionRepo;     // 생성, 계보(parent_session_id, end_reason), 보관
    fn messages(&self) -> &dyn MessageRepo;     // 추가, 범위 조회, 시스템 프롬프트 스냅샷
    fn search(&self) -> &dyn SearchRepo;        // FTS5 (일반 + trigram)
    fn usage(&self) -> &dyn UsageRepo;
    fn leases(&self) -> &dyn TurnLeaseRepo;     // 턴 리스, 압축 잠금, 펜스
    fn routing(&self) -> &dyn RoutingRepo;      // 게이트웨이 세션 바인딩
    fn workers(&self) -> &dyn WorkerRepo;       // 위임·압축 실행 원장
    fn maintenance(&self) -> &dyn MaintenanceRepo;
}
```

- SQLite: 파일당 단일 writer 연결, `BEGIN IMMEDIATE` + 지터 재시도, WAL. rusqlite는 동기이므로 전용 writer 스레드와 채널로 감싼다.
- 오류 분류는 원본을 따른다: Transient / Permanent / Corrupt, `FenceStale`, `TurnLeaseLost`.
- `hermes-store`에 **계약 테스트 킷**을 넣고 인메모리 참조 구현과 SQLite 백엔드가 같은 테스트를 통과하게 한다(원본 `tests/contracts/`를 번역).
- 보존: 3일 유휴 시 자동 보관, 90일 후 정리.

### 5.9 플러그인과 훅 (`hermes-plugin-host`)

| 계층 | 형태 | 용도 |
|---|---|---|
| 내장 | Rust 크레이트 + cargo feature | 프로바이더, 웹 검색 백엔드, 플랫폼 어댑터, 메모리 프로바이더 |
| 호스트 플러그인 | 자식 프로세스 + 길이 프레임 JSON (stdio) | 서드파티 확장. 언어 무관. Python 호환 호스트를 함께 제공 |
| MCP | 표준 MCP 서버 | 도구만 추가하면 되는 경우의 권장 경로 |

- `HookBus`: 원본 `VALID_HOOKS`의 이름을 유지한다(`pre/post_tool_call`, `transform_tool_result`, `pre/post_llm_call`, `on_session_*`, `subagent_*`, `pre_gateway_dispatch` 등). 훅 페이로드는 serde 구조체로 고정해 프로세스 경계를 넘을 수 있게 한다.
- 플러그인 등록 표면(`register_tool`, `register_platform`, `register_memory_provider` 등)은 매니페스트 `plugin.yaml` + 핸드셰이크 메시지로 선언한다.
- **Python 호환 호스트**: 원본의 `plugin_host*.py` 와이어를 따르는 작은 Python 패키지. 기존 플러그인의 `register(ctx)`를 그대로 호출하고 `ctx` 메서드를 RPC로 중계한다. 원본에서도 라이브 게이트웨이 객체가 필요한 `ctx` 메서드는 호스트 모드에서 지원하지 않으므로 같은 제약을 둔다.
- 카탈로그 설치(고정 SHA의 git clone)는 지원하되, Python 의존성 설치는 플러그인별 독립 venv로 분리한다.

### 5.10 게이트웨이 (`hermes-gateway`, `hermes-platforms`)

```rust
#[async_trait]
pub trait PlatformAdapter: Send + Sync {
    fn caps(&self) -> AdapterCaps;   // edit, typing, draft_streaming, max_len, 미디어 종류
    async fn connect(&self, inbound: mpsc::Sender<InboundEvent>, reconnect: bool) -> Result<()>;
    async fn disconnect(&self) -> Result<()>;
    async fn send(&self, chat: &ChatId, msg: OutboundMessage) -> Result<SendResult>;
    async fn edit(&self, _m: &MessageRef, _c: &str) -> Result<()> { Err(Unsupported.into()) }
    async fn typing(&self, _chat: &ChatId, _on: bool) -> Result<()> { Ok(()) }
    async fn interact(&self, _chat: &ChatId, _p: InteractivePrompt) -> Result<()> { Err(Unsupported.into()) }
    fn format(&self, markdown: &str) -> String;
}
```

- 세션 키 형식은 원본과 같다: `agent:<profile|main>:<platform>:<chat_type>[:scope][:chat_id][:thread_id][:user]`.
- 러너: 인바운드 정규화(`RoutingIdentity`) → 권한 → 가드(세션 활성 중 입력 큐잉, `/stop /new /queue /status /approve /deny` 가로채기) → 턴 실행 → 스트리밍 소비자(메시지 편집) → 전달 원장.
- 스트리밍 초안 불변식 4개(접두 안정, `finish`가 최종본 선언, 중간 전송 표시, 최종본은 편집으로 정합)를 스트리밍 소비자의 타입에 반영한다.
- 한 프로세스가 여러 프로필을 서빙한다. 세션마다 `Arc<Scope>`를 묶는다.
- 플랫폼별 구현 수단:

| 플랫폼 | Rust 수단 | 단계 |
|---|---|---|
| Telegram | teloxide 또는 Bot API 직접 호출 | P4 |
| Discord | serenity / twilight (음성은 songbird) | P4 |
| Slack | Web API + Socket Mode WebSocket 직접 구현 | P4 |
| OpenAI 호환 API 서버, 웹훅 | axum | P4 |
| Email | async-imap + lettre | P6 |
| Matrix | matrix-rust-sdk (E2EE 포함) | P6 |
| Mattermost, ntfy, IRC, LINE, SMS(Twilio), WhatsApp Cloud | REST / WebSocket 직접 | P6 |
| Signal, SimpleX | 외부 데몬에 HTTP / WebSocket (원본과 동일) | P6 |
| WhatsApp(Baileys), iMessage(photon) | 기존 Node 사이드카 유지 | P6 |
| Teams, Google Chat | REST | P6 이후 |
| 카탈로그 플랫폼 118개 | Python 호환 호스트 경유 | P5 이후 |

### 5.11 크론 (`hermes-cron`)

- `cron/jobs.json` 형식 유지, 권고 잠금.
- 스케줄: 기간(`30m`), every 구문, 5필드 cron, ISO 일회성. 타임존 고정과 `grace_minutes`.
- 불변식: 디스패치 전에 `next_run_at` 전진(최대 1회 실행), 충돌 복구용 `pending_slot`, 따라잡기 창은 주기의 절반(120초–2시간), 홈별 틱 잠금.
- 전달은 게이트웨이의 `delivery` 대상(명시 `platform:chat`, 홈 채널, 원점, 로컬)을 쓴다.

### 5.12 RPC, 프론트엔드, ACP

- `hermes-rpc`: 줄 단위 JSON-RPC, WebSocket `/api/ws`(일회용 티켓, 프로토콜 `hermes-gateway-v1`)와 stdio. 양방향이다(서버 → 클라이언트 요청: 승인, clarify, sudo, secret).
- 구현 순서: `session.*`, `prompt.submit`, `slash.exec`, `complete.*`, `config`, `model`, `tools`, `mcp` → 나머지. 미구현 메서드는 표준 "method not found"로 응답해 프론트엔드가 기능을 숨기게 한다.
- 계약 타입은 원본 `gateway-contract.openrpc.json`에서 `xtask`로 Rust 타입을 생성한다. 손으로 옮기지 않는다.
- 웹 대시보드의 TUI 임베드: `portable-pty` + WebSocket 바이트 브리지.
- ACP: Rust용 `agent-client-protocol` 크레이트로 stdio 서버 구현. 세션, 프롬프트, 취소, 권한, MCP 서버 전달을 매핑한다.

### 5.13 CLI (`hermes-cli`)

- clap derive. 원본 서브커맨드 약 69개 중 1차 대상: `chat`, `resume`, `send`, `setup`, `config`, `model`, `tools`, `profile`, `login`/`logout`/`auth`, `sessions`, `memory`, `skills`, `mcp`, `cron`, `gateway`, `approvals`, `doctor`, `logs`, `status`, `import`, `completion`.
- 슬래시 명령: 원본처럼 `CommandDef` 표 하나에서 CLI, 게이트웨이 도움말, 자동완성, Telegram 메뉴를 모두 파생한다. 디스패치는 enum 매칭이다.
- REPL: 1차는 `reedline` 기반(멀티라인, 히스토리, 슬래시 자동완성, 상태 줄, Esc 인터럽트)에 `termimad` 류 마크다운 렌더. 풍부한 TUI는 기존 `ui-tui`(Node)를 RPC로 붙이는 것이 먼저이고, `ratatui` 네이티브 TUI는 선택 과제다.
- 스킨은 순수 데이터(YAML)라서 그대로 읽는다. i18n은 `locales/*.yaml` 17개 언어를 그대로 읽는 단순 로더.
- `hermes self-update`: 릴리스 바이너리 교체 + 설정·DB 스냅샷. 원본 update 24k 줄을 대체한다.

---

## 6. 주요 의존 크레이트 (후보)

| 용도 | 크레이트 |
|---|---|
| 런타임, 취소 | tokio, tokio-util |
| HTTP, SSE | reqwest (rustls + OS 인증서 저장소 검증), eventsource-stream |
| 직렬화 | serde, serde_json, YAML 크레이트(아래 위험 R3) |
| SQLite | rusqlite (bundled, FTS5) |
| CLI, REPL | clap, reedline, crossterm |
| 서버 | axum, tokio-tungstenite |
| 프로세스, PTY | tokio::process, portable-pty, sysinfo |
| MCP | rmcp (공식 Rust SDK) |
| AWS | aws-sdk-bedrockruntime |
| 정규식, 검색 | regex, fancy-regex, grep / ignore |
| 스키마, 타입 생성 | schemars, jsonschema |
| 스케줄 | croner, chrono-tz |
| 관측 | tracing, tracing-appender |
| 플랫폼 | teloxide, serenity, matrix-sdk, async-imap, lettre |

버전과 유지보수 상태는 착수 시점에 다시 확인한다. 이 표는 방향이며 검증된 선정이 아니다.

---

## 7. 테스트 전략

1. **적합성(conformance)** — 원본 픽스처를 `xtask sync-fixtures`로 기준 커밋에서 복사해 입력으로 쓴다.
   - 프롬프트 표면: 시스템 프롬프트와 `tools[]`가 골든과 바이트 일치.
   - 프로바이더 와이어: 같은 대화 입력에 대해 요청 본문 JSON이 스냅샷과 일치.
   - 저장소 계약: 참조 구현과 SQLite가 같은 계약 테스트 통과.
   - 플랫폼 마크다운 벡터: slack / telegram / discord / whatsapp.
2. **재생 테스트** — 녹화된 SSE 스트림을 `Transport::parse_stream`에 넣어 정규화 결과를 검증한다. 실제 API 호출 없이 CI에서 돈다.
3. **속성 테스트** (`proptest`) — 압축 경계가 tool 묶음을 가르지 않는다, 역할 교대가 유지된다, 배치 계획기가 경로가 겹치는 쓰기를 동시에 실행하지 않는다, 크론이 중복 실행하지 않는다.
4. **차등 테스트** — 승인 탐지기에 원본 테스트의 명령 코퍼스를 넣어 판정을 비교한다.
5. **E2E** — 임시 `HERMES_HOME`에서 모의 프로바이더 서버(axum)를 상대로 턴 전체를 실행한다.

원본 테스트 206만 줄은 번역하지 않는다. 행동 계약에 해당하는 것만 위 5개 범주로 추린다.

---

## 8. 위험과 대응

| # | 위험 | 대응 |
|---|---|---|
| R1 | 원본이 매우 빠르게 변한다. 포팅 중에 기준이 움직인다. | 기준 커밋 고정. 분기마다 `prompt_surface`, 와이어 스냅샷, 설정 버전의 diff만 추적해 반영. |
| R2 | 범위 폭주. 125만 줄을 따라가다 아무것도 완성하지 못한다. | §9의 단계마다 종료 기준을 두고, 단계가 끝나기 전에는 다음 단계의 기능을 넣지 않는다. |
| R3 | 주석을 보존하는 YAML 왕복 편집. 원본은 ruamel을 쓰고 Rust에는 동급 라이브러리가 확인되지 않았다. | 읽기는 일반 파서. `config set`은 해당 키의 줄만 고치는 최소 편집기를 구현하고, 실패하면 주석 손실을 경고한 뒤 전체 재직렬화. |
| R4 | 승인 정규식 이식 중 탐지 누락. | 패턴 표를 기계적으로 옮기고 원본 테스트 코퍼스로 차등 검증. 통과 전에는 `manual` 모드만 허용. |
| R5 | Python 의존 도구(`execute_code`, `browser_exec`). | 호스트 Python이 있을 때만 활성화. 없으면 도구 목록에서 제외. |
| R6 | 플러그인 호환 호스트가 `ctx` 표면 약 50개를 다 중계하지 못한다. | 카탈로그 상위 플러그인이 쓰는 메서드부터 지원하고 지원 표를 공개. |
| R7 | OAuth 흐름(Nous Portal, Codex, Anthropic 로그인 채택 등)은 각 서비스 약관과 클라이언트 ID에 묶여 있다. | API 키 인증을 먼저 완성. OAuth는 프로바이더별로 약관을 확인한 뒤 추가. |
| R8 | Windows·Termux 지원이 원본 코드의 큰 비중을 차지한다. | 1차 지원은 Linux, macOS. Windows는 P6, Termux는 그 이후. |

---

## 9. 단계 계획

각 단계는 단독으로 쓸 수 있는 산출물로 끝난다. 규모는 원본 LOC와 삭제 대상 비율에서 추정한 **대략적인 Rust 코드량**이며 측정값이 아니다.

| 단계 | 내용 | 종료 기준 | 추정 규모 |
|---|---|---|---|
| **P0 기반** | workspace, `types`, `scope`, `config`(읽기 + 기본값), `platform`, 로깅, 픽스처 동기화 | 원본 `config.yaml`과 `.env`를 손실 없이 로드 | 8–12k |
| **P1 최소 에이전트** | `providers`(chat_completions, anthropic_messages, API 키), 턴 루프, 도구 레지스트리, 파일·터미널(local) 도구, `hermes chat -q` | 모의 서버 E2E 통과, 와이어 스냅샷 2종 일치 | 20–30k |
| **P2 완결된 CLI** | SQLite 저장소 + 세션 재개·검색, 프롬프트 조립(골든 일치), 캐시 브레이크포인트, 압축, 승인, REPL, 슬래시 명령 핵심, 메모리, 스킬 | 프롬프트 표면 골든 일치, 저장소 계약 통과, 일상 코딩 작업에 사용 가능 | 35–50k |
| **P3 확장** | MCP 클라이언트, 서브에이전트, 웹 검색·추출·비전, tool_search, 자격 풀·폴백, codex_responses·bedrock, docker·ssh 백엔드 | 원본 코어 도구의 1차 목록 전부 동작 | 30–40k |
| **P4 게이트웨이** | 러너, Telegram·Discord·Slack, API 서버, 웹훅, 크론, 전달 | 세 플랫폼에서 스트리밍 편집과 승인이 동작, 크론 불변식 속성 테스트 통과 | 40–60k |
| **P5 플러그인·RPC** | 플러그인 호스트 + Python 호환 호스트, 훅 버스, gateway JSON-RPC 핵심 메서드, ACP | 기존 `ui-tui`가 Rust 백엔드에 접속해 대화 가능, Python 플러그인 1개 이상 로드 | 30–45k |
| **P6 폭 넓히기** | 나머지 플랫폼, 음성(TTS/STT), 이미지 생성, 브라우저, kanban, 스킬 허브·큐레이터, Windows, self-update, 대시보드 백엔드 | 항목별 개별 판정 | 60k 이상 |

P0–P2가 끝나면 "CLI 코딩 에이전트"로서 원본의 핵심 가치가 재현된다. P4까지가 README가 말하는 제품의 뼈대다.

---

## 10. 원본 → Rust 대응표

| 원본 | Rust 크레이트 | 처리 |
|---|---|---|
| `run_agent.py`, `agent/turn_*.py`, `conversation_loop.py` | `hermes-agent` | 재설계 (상태 기계) |
| `agent/transports/`, `*_adapter.py`, `providers/`, `plugins/model-providers/` | `hermes-providers` | 포팅 + 데이터화 |
| `agent/context_compressor*`, `conversation_compression*` | `hermes-agent::compress` | 포팅 (mixin 12개를 한 모듈로) |
| `agent/auxiliary_*` | `hermes-providers::aux` | 단순화 |
| `agent/credential_pool*`, `hermes_cli/auth*` | `hermes-providers::auth` | 포팅 |
| `agent/subagents/` | `hermes-subagents` | 포팅 (스레드 → 태스크) |
| `agent/redact*`, `approval/` | `hermes-approval` | 포팅 (표는 기계적 이식) |
| `tools/registry.py`, `calls.py`, `results.py`, `toolsets.py`, `deferral.py` | `hermes-tools` | 재설계 (전역 등록 제거) |
| `tools/builtin/files/`, `terminal_tool.py` 등 | `hermes-tools-builtin` | 포팅 |
| `tools/mcp/` | `hermes-mcp` | rmcp 위에 재작성 |
| `terminal_backends/` | `hermes-terminal` | 포팅 |
| `persistence/`, `sqlite_support.py`, `session_*.py` | `hermes-store`, `hermes-store-sqlite` | 포트는 유지, 스키마는 자체 |
| `hermes_constants.py`, `hermes_scope.py` | `hermes-scope` | 재설계 (contextvar → 인자) |
| `hermes_cli/config*` | `hermes-config` | 포팅 |
| `cli.py`, `hermes_cli/cli_*_mixin.py`, `commands.py`, `subcommands/` | `hermes-cli` | 재작성 |
| `gateway/`, `plugins/platforms/` | `hermes-gateway`, `hermes-platforms` | 재설계 + 어댑터별 재작성 |
| `cron/` | `hermes-cron` | 포팅 |
| `tui_gateway/` | `hermes-rpc` | 계약에서 타입 생성 후 구현 |
| `acp_adapter/` | `hermes-acp` | 재작성 |
| `hermes_cli/plugins*`, `plugin_host*` | `hermes-plugin-host` | 재설계 |
| `skills/`, `optional-skills/`, `locales/` | `assets/` | 데이터 그대로 사용 |
| `pm/`, `hermes_cli/update_*`, `*_migration/`, `hermes_bootstrap.py`, shim 52개 | — | 삭제 |
| `apps/`, `ui-tui/`, `web/` (TypeScript) | — | 재사용 (RPC 계약 경유) |
| `evals/`, `batch_runner.py`, `trajectory_compressor.py` | (후순위) | 보류 |

---

## 11. 착수 전 결정이 필요한 사항

1. **호환 수준.** 이 문서는 "사용자 파일 형식은 호환, DB와 홈 디렉터리는 분리"(D8, D10)를 가정한다. 원본을 제자리에서 대체하는 드롭인이 목표라면 원본 SQLite 스키마 v35와 마이그레이션 이력까지 그대로 구현해야 하고 P2가 크게 늘어난다.
2. **프론트엔드.** 기존 TypeScript TUI·데스크톱을 RPC로 재사용(가정)할지, Node 의존 없는 순수 Rust TUI(`ratatui`)를 따로 만들지.
3. **플랫폼 우선순위.** P4의 첫 세 플랫폼을 Telegram·Discord·Slack으로 잡았다. 실제 사용할 플랫폼이 다르면 바꾼다.
4. **프로젝트 이름과 공개 범위.** 공개 저장소로 낼 경우 이름과 고지 문구를 정해야 한다.
