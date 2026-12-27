# agent-kakao-relay

[English](README.md)

고른 카카오톡 방의 메시지를 읽어 Mac의 JSON 파일로 저장하는 macOS용 프로그램입니다. 카카오톡 앱을 macOS 손쉬운 사용(Accessibility) 기능으로 읽습니다.

> **비공식 프로젝트입니다.** 주식회사 카카오와 관련이 없으며, 카카오의 승인이나 지원을 받지 않았습니다. 카카오톡은 해당 권리자의 상표입니다.
>
> **개발 초기라 아직 일반 사용에 맞지 않습니다.** 배포판이 없습니다. 설치와 제거 안내는 [#7](https://github.com/STAIxBWLB/agent-kakao-relay/issues/7)에서 준비합니다. 실행하기 전에 [위험](#위험)을 먼저 읽으세요.

Rust 서비스와 CLI는 `agent-kakao-relay`, Swift 손쉬운 사용 드라이버는 `agent-kakao-driver`로 빌드합니다.

## 하는 일

- 켜 둔 방을 하루 한 번 또는 일정한 간격으로 열어 최근 메시지를 읽습니다.
- 메시지 하나를 JSON 파일 하나로 저장하고, 이미 저장한 메시지는 건너뜁니다.
- 선택하면 파일 메시지의 `Save`를 누르고 저장된 위치를 기록합니다.
- 선택하면 따로 허용한 방에 글을 보냅니다. 기본값은 꺼짐입니다.
- 상태와 방 설정을 로컬 웹 화면에 보여 줍니다.

하지 않는 일:

- 카카오 API, 네트워크 프로토콜, 카카오톡 데이터베이스를 쓰지 않습니다. 앱 화면에 보이는 것만 읽습니다.
- 지난 대화 전체를 가져오지 않습니다. 한 번에 방마다 최근 메시지를 최대 100개(기본 30개) 읽으며, 카카오톡도 방을 열 때 60행 정도만 불러옵니다.
- 대화에 표시된 사진은 내려받지 않습니다. 사진이 있었다는 사실만 기록합니다.
- 이미지나 파일을 보내지 않습니다.
- 사용자를 방해하지 않고 동작하지는 못합니다. 읽을 때 방 창을 열고 카카오톡을 맨 앞으로 가져오며, **대화가 읽음으로 표시될 수 있습니다**.

## 위험

**설치 전 안내**

이 비공식 도구는 본인 계정으로 대화를 개인적·비상업적 목적으로 보관하기 위한 것입니다. macOS 손쉬운 사용 기능으로 공식 Mac 앱을 조작합니다. 대화가 읽음으로 표시되고 다른 사람의 이름, 메시지, 첨부 파일이 암호화되지 않은 채 저장될 수 있습니다. 폴더를 동기화하면 다른 사람에게 자료가 공유될 수 있고 계정 이용이 제한될 수도 있습니다. 수집을 켜기 전에 대상 방과 권한, 저장 위치를 확인하세요.

- **범위.** [MIT 라이선스](LICENSE)는 릴레이 코드에 적용됩니다. 카카오 서비스 이용이나 다른 사람의 정보 보관을 허가하지 않습니다. 릴레이는 앱 수정, 비공개 데이터베이스 열람, 프로토콜 역분석, 보호조치 우회를 하지 않습니다.
- **다른 사람.** 메시지, 이름, 파일은 다른 사람의 것이기도 합니다. 적용되는 개인정보 보호법을 지키고, 필요한 방만 수집하고, 수집한 내용을 공개하지 마세요.
- **일반 파일.** 수집한 메시지는 암호화되지 않습니다. 데이터 폴더가 동기화 폴더 안에 있으면 그 폴더에 접근할 수 있는 모든 기기와 사람이 읽을 수 있습니다.
- **로컬 웹 화면.** 토큰은 비밀번호처럼 관리하세요. 토큰을 읽고 로컬 포트에 접근할 수 있는 사람은 자료를 보고 설정을 바꿀 수 있습니다. 프로필을 공유 폴더에 두지 마세요. [로컬 접근](#로컬-접근)을 참고하세요.
- **방 선택.** 새 프로필은 빈 방 목록으로 시작합니다. 예시 설정에 있는 가상의 방 12개는 모두 켜져 있어 파일을 그대로 복사하면 해당 항목이 활성화됩니다.
- **손쉬운 사용과 자동화 권한.** 이 권한이 있으면 다른 앱을 조작할 수 있습니다. 직접 빌드했거나 믿을 수 있는 실행 파일에만 허용하세요.

알려진 한계와 취약점 비공개 신고 방법은 [SECURITY.md](SECURITY.md)에 있습니다.

### 약관과 정책

정책 확인일 2026-12-27 (한국 시각). 본인이 참여한 대화를 개인적으로 보관할 때 다른 참여자를 식별할 수 있는 정보까지 저장해도 되는지는 확인되지 않았습니다.

- [카카오 통합서비스약관 제12조 제1항](https://www.kakao.com/policy/terms?lang=ko&type=ts)은 사전 승낙 없는 서비스 정보의 복제·유통을 제한하고(제2호) 다른 이용자의 개인정보 수집·저장·공개를 금지합니다(제13호). 로컬에만 저장해도 발신자 이름과 시각, 본문을 조합하면 개인을 식별할 수 있습니다.
- [카카오톡 비정상 이용 정책](https://talksafety.kakao.com/policy/stability/abnormalusage)은 개인정보 부정 수집, 프로토콜 악용 등 허용되지 않은 이용에 대해 영구 이용제한까지 가능하다고 설명합니다.
- [DevTalk 답변](https://devtalk.kakao.com/t/topic/151892/3)은 화면을 읽고 버튼을 조작하는 상업용 오픈채팅 관리 자동화를 금지 대상으로 설명합니다. 개인 보관 사례에 대한 판단은 담겨 있지 않습니다.
- [카카오디벨로퍼스 운영정책 제17조와 제18조](https://developers.kakao.com/terms/ko/site-policies)는 카카오 플랫폼 서비스를 이용해 개발한 제품의 명칭과 아이콘, 제휴를 오인하게 하는 표현을 제한합니다. 손쉬운 사용 기반 도구와 이름에 포함된 `kakao`에 이 지침이 어떻게 적용되는지는 미정입니다. 카카오의 로고나 그림은 포함하지 않습니다.

## 필요한 것

- macOS 13 이상. CI는 Apple silicon의 macOS 15에서 빌드하고 시험합니다. 그 밖의 환경은 자동으로 시험하지 않습니다.
- 로그인된 Mac용 카카오톡. Mac도 로그인되어 있고 화면이 잠겨 있지 않아야 합니다. CI는 카카오톡을 실행하지 않으므로 카카오톡이 업데이트되면 읽기가 깨질 수 있습니다.
- 빌드 도구: Rust 도구 모음과 Swift 5.9 이상(Xcode 또는 명령줄 도구). Node.js는 웹 화면 테스트에만 필요합니다.

카카오톡 화면의 한국어와 영어 표시를 모두 인식합니다. 다만 파일 경고 하나에 자동으로 답하는 기능은 영어 화면에서만 동작합니다([파일](#파일) 참고).

## 데이터 흐름

```text
카카오톡 창
  -> agent-kakao-driver      창의 글자, 위치, 표시를 읽음
  -> agent-kakao-relay       보낸 사람, 시각, 본문, 첨부를 찾음
  -> <sync_root>/messages/  메시지마다 JSON 파일 하나
```

릴레이는 로컬에 파일을 씁니다. 동기화나 백업 서비스는 데이터 폴더, 다운로드 폴더, 설정과 진단 자료를 각각 복사할 수 있습니다. 각 위치의 접근 권한을 확인하세요. 보내기를 켜면 동기화된 발신함에 쓸 수 있는 사람은 누구나 허용된 방에 전송을 요청할 수 있습니다.

| 위치 | 내용 |
| --- | --- |
| `<sync_root>/messages/<room-slug>/YYYY-MM-DD/` | 방 제목, 보낸 사람 이름, 본문, 첨부 이름이 든 메시지 |
| `<sync_root>/media/captured.jsonl` | 저장한 파일마다 한 줄: 방, 보낸 사람, 파일 이름, 크기, 경로 |
| `<sync_root>/rooms/rooms.json` | 마지막으로 읽은 방 목록: 제목, 마지막 메시지 미리보기, 설정. 켜지 않은 방도 들어갈 수 있습니다. |
| `<sync_root>/status/` | `relay.json`(60초마다 갱신하는 동작 신호)과 `last-cycle.json`(마지막 수집 결과) |
| `<sync_root>/outbox/` | 보내기 요청(`pending/`)과 결과(`done/`). 본문이 들어 있습니다. |
| `files.download_dir` | 카카오톡이 저장한 파일 |
| `~/.agent-kakao-relay/` | 설정(`config.yaml`), 자동 생성 토큰(`ui.token`), 실행 파일(`bin/`), 로컬 상태(`state/`) |

`state/`에는 로그, 중복 확인 기록, 읽기·실패 이력, 진단 스냅샷과 구조 덤프가 있습니다. 파일 이름만으로 방을 알아볼 수도 있습니다. 복구 중에는 `send-inflight/`에 발신 본문이, `room-rename.json`에 UI 토큰을 포함한 전체 설정이 남을 수 있습니다.

복구 계획을 적용하면 목록에 있는 원본 파일이 `<sync_root>/quarantine/`이나 `--quarantine`으로 지정한 폴더로 이동합니다. 원래 경로에는 파일이 남지 않습니다.

### 기록 제거

폴더를 사용하는 모든 Mac에서 릴레이를 종료하고 자동 재시작을 끄세요. 삭제 전에 대기 중인 발신 요청과 처리 결과, 복구 표시 파일을 함께 확인하세요. 요청이 남아 있는데 처리 결과가 사라지면 중복 전송될 수 있습니다. 결과가 불명확한 전송은 재시도하지 마세요.

지우려는 릴레이 기록만 골라 삭제하세요. 메시지, 방 미리보기, 상태, 발신함, 파일 목록, 다운로드한 파일, 격리 폴더, 로컬 상태와 로그를 각각 확인하세요. 파일 목록에서 항목을 지워도 다운로드한 파일은 남습니다. 공유 폴더의 다른 파일은 보존하세요. 동기화된 기기와 버전 기록, 휴지통, 백업도 확인하세요. 로컬 파일을 지워도 카카오톡 대화는 남으며 다음 수집 때 화면에 보이는 메시지가 다시 저장될 수 있습니다.

## 빌드와 테스트

```bash
git clone https://github.com/STAIxBWLB/agent-kakao-relay
cd agent-kakao-relay
cargo build --release
helpers/agent-kakao-driver/build.sh --no-install
cp helpers/agent-kakao-driver/target/agent-kakao-driver target/release/
```

마지막 명령은 드라이버를 `target/release/agent-kakao-relay` 옆에 복사합니다. 서비스를 설치하지 않아도 릴레이가 드라이버를 찾을 수 있습니다. 테스트 명령은 [CONTRIBUTING.md](CONTRIBUTING.md)에 있으며 카카오톡이 없어도 됩니다.

## 설치 상태

**이 릴레이를 시작하기 전에** 이전 릴레이를 중지하고 자동 재시작을 끄거나, `~/.agent-kakao-relay/config.yaml`에서 `sync_root`를 별도 폴더로 지정하세요. 두 버전 모두 기본 데이터 폴더는 `~/kakao-relay-data`이지만 `send-queue.lock`은 각자의 상태 폴더에 따로 둡니다. 두 릴레이가 같은 발신함을 처리하면 같은 요청이 두 번 전송될 수 있습니다.

이 버전은 `~/.agent-kakao-relay/`에 설정, 실행 파일과 상태를 별도로 두며 이전 설치본의 데이터를 가져오지 않습니다. 릴레이는 실행 파일과 같은 폴더, `~/.agent-kakao-relay/bin`, 검색 경로 순으로 `agent-kakao-driver`를 찾습니다. 설치 스크립트는 `~/.local/bin/akakao`를 릴레이의 심볼릭 링크로 만들며 이미 있는 다른 명령을 덮어쓰지 않습니다.

처음 설치하면 `deploy/setup.sh`가 빈 방 목록으로 릴레이를 시작합니다. 이전에 설치한 예시 방을 포함해 기존 설정은 그대로 유지됩니다. 기존 프로필을 시작하기 전에 방 목록, 수집 일정, 저장 폴더를 확인하세요.

설치 스크립트는 실행 파일을 설치하고 로그인 키체인에 보관하는 자체 서명 인증서로 서명한 뒤 LaunchAgent를 등록하고 `doctor`를 실행합니다. 서비스 레이블과 재사용하는 로컬 서명 인증서 이름은 모두 [deploy/service-id](deploy/service-id)에 적힌 `com.staix.agent-kakao-relay`입니다. 드라이버 식별자는 `com.staix.agent-kakao-relay.driver`입니다. 공개 배포판의 서명 방식은 [#8](https://github.com/STAIxBWLB/agent-kakao-relay/issues/8)에서 별도로 정합니다.

오프라인 점검에는 `target/release/agent-kakao-relay help` 또는 `target/release/agent-kakao-relay doctor --config-only`를 사용하세요. 일반 `doctor`는 카카오톡을 실행하거나 권한 요청 창을 띄울 수 있습니다.

## 설정

설정 파일은 `~/.agent-kakao-relay/config.yaml`입니다. 모든 항목의 설명은 [config.example.yaml](config.example.yaml)에 있습니다.
기존 설정 파일은 `chmod 600 ~/.agent-kakao-relay/config.yaml`로 권한을 제한해 UI 토큰을 보호하세요. 파일을 읽을 때는 권한이 바뀌지 않습니다.

| 항목 | 기본값 | 뜻 |
| --- | --- | --- |
| `sync_root` | `~/kakao-relay-data` | 데이터 폴더. 동기화되는 폴더로 정하면 그 폴더에 접근할 수 있는 사람은 모두 메시지를 읽을 수 있습니다. |
| `chats[]` | [위험](#위험) 참고 | 방 목록. `name`은 카카오톡의 방 제목과 정확히 같아야 합니다. |
| `chats[].enabled` | `false` | 이 방을 읽음 |
| `chats[].send_allowed` | `false` | 이 방에 보내기 허용 |
| `chats[].files_allowed` | `false` | 이 방의 파일 다운로드 허용 |
| `chats[].priority` | `medium` | `high`, `medium`, `low` |
| `chats[].kind` | 없음 | `direct`(1:1) 또는 `group`(단체). 제목이 같은 두 방을 구분할 때 씁니다. |
| `schedule.time` | 없음(예시: `"03:00"`) | 매일 실행할 한국 시각 `HH:MM`([#5](https://github.com/STAIxBWLB/agent-kakao-relay/issues/5)). 그때 Mac이 잠들어 있었으면 같은 날 나중에 한 번 실행합니다. |
| `poll_interval_seconds` | `300` | `schedule`이 없을 때만 씁니다. 최소 60. |
| `read_limit` | `30` | 한 번에 방마다 읽을 메시지 수. 최대 100. |
| `collect.expand_long` | `true` | 긴 메시지를 열어 전체 본문을 읽음 |
| `files.enabled` | `false` | 파일 저장([파일](#파일) 참고) |
| `send.enabled` | `false` | 보내기 전체 스위치 |
| `kakao.self_chat` | 없음 | 나와의 채팅. 보내기 시험은 이 방에만 보냅니다. |
| `ui.bind` | `127.0.0.1:8787` | 웹 화면 주소 |
| `ui.token` | 파일 자동 생성 | 설정에 직접 지정한 값이 있으면 그 값을 사용합니다. 모든 API 요청에 인증 토큰이 필요합니다. |

항목을 생략하면 [기본값](src/config.rs)을 적용합니다. 설정 파일이 없으면 `Config::load_or_create`가 매일 03:00 일정과 빈 방 목록을 저장합니다. 미디어 캐시 폴더도 비어 있고 파일 다운로드와 보내기는 꺼져 있습니다. 소스와 번들 모두 같은 초기 설정을 사용합니다.

## 로컬 접근

1. 릴레이를 시작하고 같은 Mac에서 `http://127.0.0.1:8787/`을 여세요. `ui.bind`를 바꿨다면 해당 주소를 사용하세요. 루프백 주소와 `localhost`만 허용합니다.
2. `~/.agent-kakao-relay/ui.token`을 로컬에서 열어 내용을 비밀번호 입력란에 붙여 넣으세요. 설정에 `ui.token`을 직접 지정했다면 그 값을 사용합니다. 토큰을 지정하지 않으면 업그레이드한 경우에도 데몬이 처음 시작할 때 사용자 전용 파일을 만들고 재시작 후에도 같은 값을 사용합니다.
3. 각 화면에서 토큰을 적용하세요. 새로고침하면 다시 입력해야 합니다. URL, 스크린샷, 로그에 토큰을 남기지 마세요. `rooms` CLI는 같은 토큰을 자동으로 읽습니다. `doctor --config-only`는 파일을 만들지 않습니다.

정적 HTML, JS, CSS만 공개됩니다. API는 읽기와 쓰기 모두 `Authorization: Bearer <token>`을 요구합니다. Host에 적힌 주소와 포트가 릴레이와 일치해야 합니다. 쓰기에는 같은 주소와 포트의 HTTP Origin도 필요합니다.

다른 앱에서 웹 UI를 쓸 때는 로컬 주소를 직접 열거나 동일 출처의 iframe을 사용하세요. 이 조건을 충족하지 못하면 브라우저에서 직접 여세요.

`ui.bind`가 루프백 범위를 벗어나면 `doctor --config-only`가 오류를 알리고 데몬도 시작을 거부합니다.

기존 스크립트도 인증 헤더를 추가해야 합니다. 기본 주소와 자동 생성한 토큰을 쓰는 경우 아래 명령으로 상태를 조회할 수 있습니다. 토큰은 파이프로 curl에 전달되며 명령행 인자나 화면에 표시되지 않습니다.

```sh
sed 's/^/Authorization: Bearer /' "$HOME/.agent-kakao-relay/ui.token" |
  curl -q --noproxy '*' -fsS -H @- http://127.0.0.1:8787/api/status
```

쓰기 요청에는 `-H 'Origin: http://127.0.0.1:8787'`도 추가하세요. 주소나 포트를 바꿨다면 요청 URL과 Origin을 함께 바꾸세요.

릴레이는 새 폴더(0700)와 파일(0600)을 사용자만 접근할 수 있게 만들고 토큰 파일을 만들거나 읽을 때 프로필 폴더의 권한을 제한합니다. 이전 파일과 동기화된 사본은 따로 확인하세요. 첨부 파일은 카카오톡이 직접 쓰므로 비공개 다운로드 폴더를 사용하세요. 릴레이는 새 다운로드를 확인하면 권한을 제한합니다. 이미 있던 파일을 메시지에 연결할 때는 권한을 바꾸지 않습니다.

## 명령

| 명령 | 하는 일 |
| --- | --- |
| `agent-kakao-relay` | 서비스와 웹 화면 실행 |
| `install` | `~/Library/LaunchAgents/com.staix.agent-kakao-relay.plist`를 만들거나 교체하고 다음 단계 안내. 이 명령만으로는 서비스가 시작되지 않음 |
| `pause`, `resume` | 예약 수집과 보내기를 멈추고 다시 시작합니다. 일시 정지 중에도 웹 화면에서 수동 수집을 실행하면 메시지가 읽음 처리될 수 있습니다. |
| `status [--json]` | 수집이 되고 있는지 표시 |
| `rooms add TITLE` | 정확한 제목으로 방 등록 |
| `rooms disable TITLE` | 방 읽기 중지, 기록은 유지 |
| `rooms rename OLD NEW` | 이름이 바뀐 방을 이어서 수집, 폴더는 유지 |
| `doctor` | 권한, 설정, 카카오톡 점검 |
| `doctor --config-only` | 파일을 쓰거나 앱을 실행하지 않고 저장된 설정만 점검 |
| `repair-messages`, `repair-senders`, `repair-engines` | 이전 버전이 남긴 중복 기록과 잘못된 기록 찾기 |
| `help <command>` | 자세한 설명 |

`config.yaml`을 편집한 뒤 `agent-kakao-relay doctor --config-only`를 실행하면 수집 대상 방 수, 수집 주기 방식, 실제 적용할 읽기 한도를 확인할 수 있습니다. 설정이 유효하면 종료 코드 0, 파일이 없거나 읽을 수 없거나 설정이 잘못됐으면 1, 명령 인자가 잘못됐으면 2를 반환합니다. 권한 요청 창을 띄우거나 방과 포트를 확인하지 않으며, 보류 중인 방 이름 변경도 처리하지 않습니다.

릴레이는 시작할 때 보류 중인 방 이름 변경을 복구한 뒤 설정을 읽거나 새로 만듭니다. 웹 화면용 포트가 이미 사용 중이면 데이터 폴더를 만들거나 수집과 보내기를 시작하기 전에 종료합니다.

`rooms`는 relay가 실행 중이어야 합니다. `repair-*`는 무엇을 할지 보여 주기만 합니다. `--apply --plan <id>`를 붙이면 목록에 나온 파일만 격리 폴더로 옮기며, 아무것도 지우지 않습니다.

## 메시지 형식

`kakao-msg/v1`. 메시지마다 파일 하나이며 경로는 `messages/<room-slug>/YYYY-MM-DD/<hhmmss>-<hash>.json`입니다.

```json
{
  "schema": "kakao-msg/v1",
  "provider": "kakao",
  "kind": "message",
  "message": {
    "id": "sha256:830ec8932d314c967007dc363966da19c2650800d7165497a23fe866f9897514",
    "chat": "Garden Club",
    "room_slug": "garden-club",
    "sender": "Mina Han",
    "is_me": false,
    "text": "Seeds arrive on Friday.",
    "sent_at": "2026-03-02T19:30:00+09:00",
    "sent_at_estimated": false,
    "captured_at": "2026-03-03T03:00:41+09:00",
    "engine": "agent-kakao-driver",
    "attachments": []
  }
}
```

- `sender`는 내 메시지면 `(me)`, 화면만으로 누가 썼는지 알 수 없으면 `(unknown)`입니다.
- `sent_at`은 분 단위입니다. `sent_at_estimated`가 `true`이면 날짜나 시각을 추정한 것이므로 확인된 값으로 쓰지 마세요.
- `attachments`에는 `{"type": "photo" | "file", "name": ..., "path": null}`이 들어갑니다. 파일이 저장된 경로는 `media/captured.jsonl`에 있습니다.
- `text_truncated: true`는 긴 메시지를 열지 못했을 때만 나옵니다. 이때 `text`는 500자 미리보기입니다.
- 새 네이티브 메시지는 `agent-kakao-driver`를 사용합니다. 기존 `maru-kakao-driver` 메시지도 수집, 오프라인 복구, 정리 명령에서 읽을 수 있습니다. 메시지 ID와 `kakao-msg/v1`, `kakao-send/v1`은 그대로 유지합니다.
- `id`는 방, 분, 보낸 사람, 본문으로 만듭니다. 같은 분에 온 똑같은 메시지는 서로 다른 id를 받습니다.

중복 확인 기록을 저장하지 못하면 다음 수집 때 기존 메시지 파일을 확인합니다. 시각을 추정한 메시지는 날짜별 폴더를 살펴 전체 ID를 비교합니다. 저장할 위치에 다른 메시지가 있으면 파일을 그대로 두고 충돌을 로그에 남깁니다.

화면에서 이 값을 읽는 방법은 [docs/native-reader.md](docs/native-reader.md)(영어)에 있습니다.

## 파일

읽기를 켠 방에서는 사진이 있다는 사실만 기록합니다. 기존 설정에 `media.cache_dirs`가 있어도 해당 폴더를 검색하거나 사진을 내려받지 않습니다. 사진 다운로드 권한은 따로 없습니다.

`files.enabled: true`이고 해당 방에 `enabled: true`와 `files_allowed: true`가 모두 있어야 `Save`를 누릅니다. 업그레이드한 경우에도 `config.yaml`에서 파일을 받을 방마다 `files_allowed: true`를 추가하고 재시작해야 다운로드가 켜집니다. `files.download_dir`를 카카오톡 설정의 Settings > Chats > "Download to:"와 **같은 폴더**로 지정하세요. 새 파일은 그 폴더에서만 찾습니다.

파일을 저장할 때마다 `media/captured.jsonl`에 한 줄(`kakao-file/v1`)이 추가됩니다. 항목은 `chat`, `room_slug`, `sender`, `name`, `size_label`, `size_bytes`, `expiry`, `time_raw`, `saved_path`, `captured_at`이며, 알 수 있으면 `message_id`도 들어갑니다. `adopted: true`는 파일과 메시지의 연결을 추정했다는 뜻입니다. 해석할 수 없는 줄은 건너뛰세요.

- `files.max_mb`(50)보다 큰 파일은 건너뜁니다. 한 번에 방마다 `files.per_cycle_limit`(30)개까지만 저장합니다.
- 친구가 아닌 사람의 파일을 저장할 때 카카오톡이 경고를 띄웁니다. `files.accept_nonfriend_warning`이 `true`(기본값)이면 그 경고의 영어 문구가 정확히 일치할 때만 `OK`를 한 번 누릅니다. 매번 직접 결정하려면 `false`로 바꾸세요.
- 그 밖의 대화 상자는 사용자가 답하도록 그대로 둡니다.

파일은 다른 사람이 보낸 것입니다. 열기 전에 확인하세요.

## 보내기

일시 정지하면 웹 화면의 보내기 테스트도 차단됩니다. 요청 파일의 이름과 JSON의 `id`는 확장자를 제외하고 같아야 합니다. 이름이 바뀐 복사본은 검증에 실패합니다. 설정 파일을 직접 편집한 뒤에는 릴레이를 재시작하고 웹 화면에서 방 설정을 저장하세요.

`send.enabled: true`이고 해당 방에 `enabled: true`와 `send_allowed: true`가 모두 있어야 보냅니다. 릴레이가 발송 직전에 다시 확인하므로 방을 끄면 이미 대기 중인 요청도 전송되지 않습니다. 요청 파일을 `outbox/pending/<id>.json`에 넣으세요.

```json
{
  "schema": "kakao-send/v1",
  "id": "2026-03-03-garden-001",
  "chat": "Garden Club",
  "text": "Thank you, see you on Friday.",
  "attachment": null,
  "requested_by": "example-script",
  "requested_at": "2026-03-03T09:00:00+09:00"
}
```

처리가 끝나면 파일을 `outbox/done/<id>.json`으로 옮기고 `"result": {"ok": true, "error": null, "sent_at": "..."}`를 덧붙입니다. 제목은 정확히 한 방과 일치해야 합니다. 첫 시도가 이미 전달됐을 수 있으므로, 실패했거나 확인하지 못한 보내기는 다시 시도하지 않습니다. 새 `id`로 다시 보내기 전에 대화를 직접 확인하세요.

요청은 1 MiB 이하의 일반 JSON 파일로 만드세요. 더 큰 요청은 거부하고 실패 기록에 본문을 복사하지 않습니다. 대기열 잠금은 같은 로컬 상태 폴더를 쓰는 프로세스 사이에서만 작동합니다. 같은 Mac에서도 발신함 하나당 릴레이 하나에서만 보내기를 켜세요.

요청에 `result`를 넣지 마세요. 값이 `null`이어도 거절합니다. 거절 결과를 로컬에 기록한 뒤 `done/`에 쓰지 못하면 다음 회차에 발송 없이 거절 결과를 복구합니다. 두 곳 모두 쓸 수 없으면 거절 기록이 남지 않아 다음 회차에 요청을 다시 평가할 수 있습니다. 이때는 릴레이를 일시 정지하고 대기 중인 요청을 확인한 뒤 쓰기 권한을 복구하세요.

완료 결과에는 참·거짓 값인 `ok`, RFC 3339 형식의 시각인 `sent_at`, 성공 시 `null`이고 실패 시 사유가 담긴 `error`가 모두 있어야 합니다. 결과가 불완전하거나 완료·복구 기록이 8 MiB를 넘으면 요청을 대기 상태로 유지합니다. 새 요청을 내기 전에 저장된 결과와 대화를 확인하세요.

이 폴더에 쓸 수 있는 사람은 허용된 방에 사용자의 이름으로 글을 보낼 수 있습니다. 필요 없으면 꺼 두세요.

## 문제 해결

먼저 `agent-kakao-relay status`와 `agent-kakao-relay doctor`를 실행하세요. 로그는 `~/.agent-kakao-relay/state/relay.log`에 있습니다.

다음 세 기준은 설정을 다시 읽어도 동일하게 적용됩니다.

- 로그가 1 MiB를 넘으면 다음 기록 전에 `relay.log.old`로 옮깁니다. 이전 로그 한 개를 보관해 최근 진단 기록을 남기고 디스크 사용량을 제한합니다.
- 일별 실행 표시 파일은 30일이 지나면 정리합니다. 파일 수를 제한하면서 최근 한 달의 누락이나 중복 실행을 확인할 수 있습니다.
- 예약된 수집이 세 밤 연속 실패하면 해당 방의 문제가 해결될 때까지 한 번만 경고합니다. 수동 재시도는 횟수에 포함하지 않습니다.

메시지를 쓰거나 기존 파일을 확인하지 못하면 앞선 메시지를 저장했더라도 해당 방을 `status/last-cycle.json`의 `last_ended.rooms_failed`에 포함합니다. `status/relay.json`의 `last_cycle_summary.causes`와 대시보드의 방별 상세 정보에 `message_storage_failed`가 표시됩니다. `<sync_root>/messages/`의 권한과 남은 공간을 확인하고, 충돌한 파일은 변경하기 전에 내용을 확인하세요. 다음 수집 때 저장된 위치부터 다시 시도합니다. 재시도에 성공하면 실패 표시가 사라집니다.

대화 내역이 모두 표시되기를 기다리는 동안 해당 방은 이번 수집의 `rooms_failed`에 포함되지 않습니다. 이전 저장 실패는 `rooms_failing`에 남고 실패한 밤의 누적 횟수도 그대로 유지됩니다.

| 증상 | 할 일 |
| --- | --- |
| 다시 빌드한 뒤 손쉬운 사용 권한이 없음 | 설치 스크립트는 로컬 서명 인증서를 재사용합니다. 서명 없이 다시 빌드한 경우 손쉬운 사용에서 이전 드라이버를 제거한 뒤 실행할 릴레이 옆의 `agent-kakao-driver`를 추가하세요. |
| 아무것도 수집되지 않음 | 카카오톡 로그인, 화면 잠금, 일시 정지 상태를 확인하세요. |
| `[SEARCH_MISS]` | 제목이 정확히 같은 방이 없습니다. 띄어쓰기, 이모지, 문장 부호를 비교하고, 방 이름이 바뀌었으면 `rooms rename`을 쓰세요. |
| `[AMBIGUOUS]` | 제목이 같은 방이 둘입니다. `kind`를 지정하거나 카카오톡에서 한쪽 이름을 바꾸세요. |
| `[SEARCH_ACTIVE]` | 카카오톡에 검색이 열려 있습니다. 검색을 닫으세요. |
| `[NOT_FRONTMOST]` | 다른 앱이 맨 앞에 있었습니다. Mac을 쓰지 않는 시간에 수집하세요. |
| `[DIALOG_OPEN]`, `[DIALOG_LEFT_OPEN]` | 카카오톡 대화 상자가 답을 기다립니다. 직접 답하세요. |
| `[SEND_UNVERIFIED]` | 보냈는지 확인하지 못했습니다. 대화를 확인하세요. 다시 보내지 않습니다. |
| 시작할 때 주소 오류(bind) | 다른 relay가 실행 중이거나 `ui.bind` 주소를 이미 쓰고 있습니다. |
| 카카오톡 업데이트 뒤 보낸 사람이 틀리거나 메시지가 빠짐 | 화면 구조가 바뀌었을 수 있습니다. **지어낸** 예시로 이슈를 만드세요. 방법은 [CONTRIBUTING.md](CONTRIBUTING.md)에 있습니다. |

실제 덤프, 로그, 화면 캡처, 이름은 이슈에 절대 첨부하지 마세요.

## 라이선스

[MIT](LICENSE). 포함된 외부 코드는 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)에 있습니다. 앞으로의 계획은 [#1](https://github.com/STAIxBWLB/agent-kakao-relay/issues/1), 변경 내역은 [CHANGELOG.md](CHANGELOG.md)를 보세요.
