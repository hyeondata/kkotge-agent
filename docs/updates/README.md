# 업데이트 기록

작업한 날마다 `YYYY-MM-DD.md` 파일 하나를 남긴다. 최신이 위.

| 날짜 | 요약 |
|---|---|
| [2026-12-15](2026-12-15.md) | 설계서, 0.1.0 첫 구현(7 크레이트), kkotge-agent 이름 확정·GitHub 공개, CI, MSRV 1.95, 웹 도구, 내장 메타검색, 문서 크롤 검색, ChatGPT 구독 로그인(실험적), MCP 클라이언트, 서브에이전트 위임, 스킬, 웹 UI, 메시징 게이트웨이 |

## 작성 규칙

- 파일 이름: `YYYY-MM-DD.md` (KST 기준). 같은 날 여러 번 작업하면 같은 파일에 덧붙인다.
- 새 파일을 만들면 위 표 맨 위에 한 줄을 추가한다.
- 설계 결정이 생기면 [../design/decisions.md](../design/decisions.md) 에 ADR 을 추가하고 여기서 번호로 링크한다.
- 구조가 바뀌면 [../design/architecture.md](../design/architecture.md) 도 같이 고친다.

## 템플릿

```markdown
# YYYY-MM-DD

> 한 줄 요약

## 요약
- 

## 변경 사항
### 추가
### 변경
### 수정
### 제거

## 검증
| 항목 | 결과 |
|---|---|
| `cargo test --workspace` | |
| `cargo clippy ... -D warnings` | |

## 알아 둘 점

## 다음 할 일
- [ ] 
```
