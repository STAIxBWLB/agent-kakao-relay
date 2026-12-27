// What the dashboard shows, worked out from /api/status. No DOM here.
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api; else root.DashboardView = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  const photoReview = '사진 확인이 필요합니다. 메뉴와 다운로드 폴더, state/photo-pending.json을 확인하세요. 확인을 마친 뒤에만 이 JSON 파일을 옮기고 다운로드를 다시 누르지 마세요.';
  const ko = {
    dashboard: "현황",
    rooms: "대화방",
    test: "전송 테스트",
    queue: "전송 목록",
    queueUnreadable: "읽기 실패",
    renamePending: "이름 변경이 저장됐지만 수집과 전송이 중단됐습니다. 저장소 접근 권한을 복구하고 릴레이를 재시작해 변경을 완료하세요. 완료 전에는 config.yaml을 수정하지 마세요.",
    tcc: "카카오톡 자동화 권한 필요",
    access: "시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용에 다음 파일을 추가하세요.",
    automation: "시스템 설정 > 개인정보 보호 및 보안 > 자동화에서 agent-kakao-relay의 System Events 제어를 허용하세요.",
    signing: "설치 스크립트는 두 실행 파일에 같은 로컬 인증서를 사용합니다. 소스에서 직접 실행한다면 릴레이 옆의 agent-kakao-driver에 손쉬운 사용 권한을 허용하세요. 다시 빌드한 뒤에는 권한을 다시 허용해야 할 수 있습니다.",
    repeated: "계속 실패하는 대화방",
    lastCycle: "최근 수집 결과",
    room: "대화방",
    read: "읽음",
    news: "새 메시지",
    files: "파일",
    problem: "문제와 해결 방법",
    nights: "최근 14일 야간 수집",
    kakao: "카카오톡",
    nextRun: "다음 실행",
    schedule: "화면은 5초마다 갱신 · 릴레이는 60초마다 상태 기록",
    sync: "동기화 폴더",
    sender: "보낸 사람",
    name: "파일명",
    state: "상태",
    message: "메시지",
    time: "시각",
    errors: "최근 오류",
    find: "대화방 찾기 및 등록",
    findHelp: "아래 목록에서 대화방을 선택하거나 정확한 이름을 입력하세요. 등록 즉시 저장되며 전송은 꺼진 상태입니다. 확인 중 대화방이 열리고 메시지가 읽음 처리될 수 있습니다.",
    exact: "대화방 이름",
    exactHint: "카카오톡에 표시된 이름 그대로 입력",
    kind: "대화방 유형",
    unknownKind: "유형 모름",
    direct: "1:1 채팅",
    group: "그룹 채팅",
    registerPriority: "등록 우선순위",
    high: "높음",
    medium: "보통",
    low: "낮음",
    add: "확인 후 등록",
    priorityHint: "높음, 보통, 낮음 순서로 수집합니다. 표에서 바꾼 설정은 저장해야 적용됩니다.",
    scan: "목록 갱신 (약 1분)",
    save: "설정 저장",
    collectSelected: "선택한 방 수집",
    collectAll: "관리 중인 방 전체 수집",
    manualHint: "일시 정지하면 예약 수집과 보내기가 멈춥니다. 여기서 수동 수집을 실행하면 일시 정지 중에도 대화방이 열리고 메시지가 읽음 처리될 수 있습니다.",
    search: "발견한 방과 등록한 방 검색",
    filter: "대화방 검색",
    scope: "관리 여부",
    all: "모든 방",
    managedOnly: "관리 중인 방",
    unmanaged: "관리하지 않는 방",
    since: "이 날짜 이후 활동",
    prev: "이전",
    next: "다음",
    renameTitle: "관리 중인 방 이름 변경",
    target: "최근 목록에서 새 이름 선택",
    renameHint: "수집 기록과 전송·파일 다운로드 권한이 새 이름으로 옮겨집니다.",
    renameSlug: "대화방 탭에서 목록 갱신을 한 번 누른 뒤 이름 변경을 다시 시도하세요. 저장 경로 식별자(slug)가 잘못됐거나 계속 중복되면 rooms/rooms.json과 config.yaml의 renamed_slugs를 확인하세요.",
    cancel: "취소",
    rename: "이름 변경",
    repair: "관리 목록 복구",
    review: "최신 저장 설정 확인",
    discard: "변경 취소",
    history: "등록 결과 및 오류 기록",
    safety: "수집을 켜도 전송·파일 다운로드 권한은 새로 부여되지 않습니다. send.enabled가 꺼져 있으면 전송 권한을 바꿀 수 없습니다. 파일 다운로드는 방별로 선택한 뒤 설정을 저장하세요. files.enabled가 꺼져 있어도 허용을 해제할 수 있습니다.",
    selectPage: "이 페이지의 관리 중인 방 모두 선택",
    selectAll: "현재 보이는 관리 중인 방 모두 선택",
    sort: "최근 활동순 정렬",
    activity: "최근 활동",
    managed: "관리",
    priority: "우선순위",
    collectionStatus: "수집 상태",
    send_allowed: "전송 허용 (고급)",
    files_allowed: "파일 다운로드 허용",
    fileSavedOn: "허용으로 저장됨",
    fileSavedOff: "차단으로 저장됨",
    fileRegister: "방 등록 필요",
    fileAmbiguous: "같은 이름의 방 확인 필요",
    fileRepair: "관리 목록 복구 필요",
    fileGlobalOff: "전체 다운로드 꺼짐",
    fileEnableRoom: "방 수집을 먼저 켜고 저장하세요.",
    fileNoDirectory: "다운로드 폴더 미설정",
    fileAvailable: "설정상 다운로드 가능",
    fileDenied: "다운로드 안 함",
    actions: "작업",
    testTarget: "테스트 메시지는 나와의 채팅으로만 보냅니다.",
    testText: "테스트 메시지",
    testHint: "비워 두면 현재 시각이 포함된 메시지 전송",
    toSelf: "나에게 테스트 전송",
    pending: "전송 대기",
    file: "파일",
    chat: "대화방",
    text: "내용",
    done: "최근 처리 결과",
    id: "식별자",
    success: "성공 여부",
    error: "오류",
    token: "인증 토큰",
    tokenHint: "인증 토큰 입력",
    tokenHelp: "~/.agent-kakao-relay/ui.token의 내용을 복사하거나 설정에 지정한 ui.token을 입력하세요. 토큰은 이 탭의 메모리에만 보관하며 새로고침하면 다시 입력해야 합니다.",
    tokenRequired: "API 인증을 위해 토큰을 입력하세요. 토큰은 자동 저장되지 않습니다.",
    tokenApplied: "토큰을 적용했습니다. 새로고침하면 다시 입력해야 합니다.",
    tokenRejected: "인증이 거부됐습니다. 토큰 파일 또는 ui.token 설정을 확인해 다시 입력하세요.",
    sameOriginApi: "API 요청은 이 화면과 같은 출처로만 보낼 수 있습니다.",
    set: "적용",

    resultUnknown: '결과 확인 불가', noCycle: '실행 전', latest: '최근 실행 ',
    pauseFailed: '일시 정지에 실패했습니다. ', resumeFailed: '다시 시작하지 못했습니다. ',
    pauseStorage: '상태 파일을 변경하지 못했습니다. 상태 폴더의 쓰기 권한과 여유 공간을 확인하세요.',
    totals: s => '읽은 방 ' + s.read + '개 · 실패 ' + s.failed + '개' +
      (s.messages === undefined ? '' : ' · 새 메시지 ' + s.messages + '건 · 파일 ' + s.files + '개 · ' + s.duration),
    older: '에 수집하지 못했습니다. 합계는 마지막으로 방을 읽은 수집 기준입니다. ',
    finished: ' 종료 ', truncated: n => ' · 최근 회차에 일부만 읽은 방 ' + n + '개',
    peakTruncated: n => '일부만 읽은 방은 예약 수집 회차당 최대 ' + n + '개입니다.',
    partialCount: n => '일부 ' + n,
    partialLegend: '"일부"는 한 회차에 일부만 읽은 방 수의 최댓값입니다. ',
    coverageHelp: '이전 메시지가 누락됐을 수 있습니다. 카카오톡 대화와 저장된 메시지를 비교하세요.',
    deferred: ' · 파일 저장 보류 · ', failedCount: n => '실패 ' + n, newCount: n => '신규 ' + n,
    failedFiles: n => ' (실패 ' + n + ')', waitingFiles: n => ' (대기 ' + n + ')',
    notTried: '미시도', cut: ' (일부)', quiet: n => '새 소식 없는 방 ' + n + '개',
    noFiles: '아직 저장한 파일이 없습니다.', linked: '연결됨', unlinked: '연결 없음',
    filesError: '파일 목록을 읽지 못했습니다. 상태 폴더와 저장 목록의 읽기 권한을 확인하세요. ',
    streak: (room, n) => room + ' · ' + n + '일 연속 실패',
    first: ' 최초 발생 ', last: ' · 최근 발생 ', failures: n => ' · ' + n + '회 실패',
    stop: '수집 중단', stopConfirm: name => '"' + name + '" 수집을 중단할까요?\n기존 기록은 유지합니다. 대화방에서 다시 켜도 중복 저장되지 않습니다.',
    stopping: ' 수집 중단 중...', alreadyOff: ' · 이미 중단된 방입니다.', stopped: ' · 수집을 중단했습니다. 대화방에서 다시 켤 수 있습니다.',
    partial: ' · 저장했지만 관리 목록이 다릅니다. 대화방에서 확인한 후 관리 목록을 복구하세요.',
    stopFailed: ' · 수집 중단을 확인하지 못했습니다. ',
    blocked: '차단됨', paused: '일시 정지', running: '실행 중', resume: '다시 시작', pause: '일시 정지',
    unchecked: '확인 전', unknown: '확인 불가', ready: '준비됨', notReady: '준비 안 됨', writable: '쓰기 가능', readonly: '쓰기 불가',
    lastRun: '최근 실행 ', never: '기록 없음', sendOn: '전송 켜짐', sendOff: '전송 꺼짐',
    accessCause: '손쉬운 사용 권한이 없습니다.',
    automationCause: 'System Events 자동화가 차단됐습니다.',
    get accessDenied() { return this.accessCause + ' 현황 탭의 "카카오톡 자동화 권한 필요" 안내에 따라 설정하세요.'; },
    get automationDenied() { return this.automationCause + ' 현황 탭의 "카카오톡 자동화 권한 필요" 안내를 확인하세요.'; },
    pausedDue: '실행 시각이 됐습니다. 일시 정지를 해제하세요.', inProgress: ' 수집 중...', due: '실행 대기 중',
    remaining: (d,h,m,s) => (d ? d + '일 ' : '') + (d || h ? h + '시간 ' : '') + m + '분 ' + (d ? '' : s + '초 ') + '남음',
    unnamed: (n,p) => p + '회 조회했지만 이름을 확인하지 못한 방이 ' + n + '개 있습니다.',
    partialCommit: ' 일부 설정이 변경됐을 수 있습니다. 최신 저장 설정을 먼저 확인하세요.',
    unknownCommit: ' 저장 여부가 불분명합니다. 자동으로 재시도하지 않습니다. 최신 저장 설정을 먼저 확인하세요.',
    details: '기술 정보', unconfirmed: '저장 결과를 확인하지 못해 작업을 중단했습니다. 최신 저장 설정을 확인하세요. 자동으로 재시도하지 않습니다.',
    inconsistent: '저장된 설정과 관리 목록이 다릅니다. 변경 사항은 유지됩니다. 최신 설정을 확인하고 관리 목록을 복구하세요.',
    reviewFirst: ' 설정이 변경됐을 수 있습니다. 다음 작업 전에 최신 저장 설정을 확인하세요.',
    busy: (kind,room) => kind + (room ? ' · ' + room : '') + ' 작업 중입니다. 끝날 때까지 기다리세요. 다음 작업은 자동 예약되지 않습니다.',
    pendingFiles: '카카오톡에서 파일 저장 여부를 먼저 선택하세요. 기존 등록은 유지됩니다.',
    drafts: n => n + '개 방에 저장하지 않은 변경 사항이 있습니다.', conflicts: ' 저장된 설정이 바뀌었습니다. 저장 전 최신 설정을 확인하거나 변경을 취소하세요.',
    noDrafts: '변경 사항이 없습니다. 다음 작업 전에 저장 결과를 확인하세요.', saved: '표의 설정이 모두 저장됐습니다.',
    updated: '목록 갱신 ', notUpdated: '기록 없음 · 등록한 방은 계속 사용할 수 있습니다.',
    superseded: ' 새로운 요청이 들어왔습니다. 최신 저장 설정을 확인하세요.', loadError: ' 최신 설정을 불러오지 못했습니다. ',
    scanFirst: '목록을 갱신해 등록되지 않은 이름을 먼저 찾으세요.', pick: '이름 선택', current: '현재 이름 · ',
    settingsChanged: '설정이 바뀌었거나 수집 중입니다. 대화방을 다시 확인하세요.',
    renamed: (a,b) => a + ' → ' + b + ' 이름을 변경하고 기록을 유지했습니다.',
    page: (p,total,n) => p + ' / ' + total + '페이지 · ' + n + '개 방',
    requiresSend: 'send.enabled와 해당 방의 수집이 모두 켜져 있어야 합니다.', discoveredOnly: '미등록', notManaged: '아직 관리하지 않는 방입니다.',
    chooseKind: '유형 선택 필요', register: '등록', registerHint: '카카오톡에서 정확한 이름을 확인한 후 관리 목록에 추가합니다.',
    observed: '확인한 유형 · ', ambiguous: ' · 같은 이름의 방은 유형을 선택하세요. 유형까지 같으면 구별할 수 없습니다.',
    discovered: '목록에서 확인', unseen: '최근 목록에 없음', refreshHint: '등록은 유지됩니다. 목록을 갱신해 다시 확인하세요.',
    configured: '등록됨', resolved: '해결 ', readCount: n => ' · 이후 ' + n + '건 읽음',
    unsaved: '저장하지 않은 설정', validating: '대화방 확인 중...', enterName: '정확한 대화방 이름을 입력하세요.',
    openKakao: '카카오톡을 열고 현황에서 연결 상태를 확인하세요.', checking: '기존 등록 확인 중 · ',
    validate: name => name + ' 확인 중입니다. 대화방이 열리고 메시지가 읽음 처리될 수 있습니다.',
    already: '이미 등록된 방입니다. 기존 설정을 유지했습니다.', registered: '등록하고 저장했습니다. 다음 방을 추가하세요.',
    registrationFailed: '등록 실패 · ', scanning: '목록 갱신 중...', scanFailed: '목록 갱신 실패 · ',
    queuing: '수동 수집 요청 중...', manualQueued: n => '수동 수집 대기 중 · 선택 ' + n + '개 방',
    manualRejected: '수동 수집 요청이 거절됐습니다.',
    manualUnknown: '수동 수집 접수 여부를 확인할 수 없습니다. 자동으로 다시 요청하지 않습니다. 수집 현황을 확인하세요.',
    manualUnavailable: '이 수동 수집의 결과를 확인할 수 없습니다. 릴레이가 재시작됐거나 더 최근 결과로 바뀌었을 수 있습니다.',
    manualRunning: '수동 수집 중', manualStartFailed: '수동 수집 시작 실패',
    manualBlocked: '수동 수집 차단됨', manualPartial: '수동 수집 일부 실패', manualFailed: '수동 수집 전체 실패',
    manualCompleted: '수동 수집 완료', manualCheck: '관리 중인 방과 드라이버 설치 상태를 확인한 뒤 다시 요청하세요.',
    manualCounts: op => '선택 ' + op.selected + '개 방 · 시도 ' + op.attempted + '개 방 · 실패 ' + op.failed + '개 방',
    progress: (k,n,t) => k + ' 수집 중 · ' + n + '/' + t + '개 방 완료',
    draftError: '방이 사라졌습니다. 변경 사항을 확인하거나 취소하세요.',
    reload: '저장하기 전에 최신 설정을 불러오세요.', saving: '변경 사항 저장 중...',
    savedCount: n => n + '개 방을 저장했습니다. 이후 변경한 내용은 아직 저장되지 않았습니다.',
    saveFailed: '저장 실패 · ', retained: ' 변경 사항을 유지했습니다. 확인 후 다시 시도하세요.',
    repairing: '관리 목록 복구 중입니다. 편집 중인 설정은 제출하지 않습니다.',
    repaired: '관리 목록을 복구했습니다. 편집 중인 설정은 따로 저장하세요.', repairFailed: '복구 실패 · ',
    discardAll: '저장하지 않은 대화방 설정을 모두 취소할까요?', reviewAgain: '새 요청이 들어왔습니다. 최신 설정을 다시 확인하세요.',
    diff: (field,saved,draft) => field + ' 저장값 ' + saved + ', 변경값 ' + draft, missing: '없음',
    settings: (room,registered,managed) => room + ' · 등록 ' + registered + ', 관리 ' + managed,
    confirmReview: (saved,changes) => '현재 설정\n' + saved + (changes ? '\n변경 사항\n' + changes : '\n변경 사항 없음') + '\n결과를 확인하고 변경 사항은 나중에 저장하도록 남겨 둘까요?',
    reviewFailed: '설정 확인 실패 · ', sending: '전송 중...', sent: '전송했습니다.', sendFailed: '전송 실패 · ',
    checkSend: '전송 결과를 알 수 없습니다. 나와의 채팅을 확인하세요. ', successful: '성공', failed: '실패',
    ok: '완료', completed: '완료', none: '실행 없음', manual: '수동', scheduled: '예약',
    captured: '저장됨', awaiting: '확인 대기', downloading: '다운로드 중', selected: '선택',
    true: '예', false: '아니요', registration: '등록', collection: '수집', 'rename recovery': '이름 변경 복구',
    wait: n => '카카오톡에서 파일 ' + n + '개의 저장 여부를 선택하세요. 선택 전까지 이 방의 파일 수집을 보류합니다.',
    noNews: '수집 문제가 없고 새 소식도 없습니다.', noResults: '현재 또는 최근 시도의 대화방 결과가 없습니다.',
    noReads: '릴레이 시작 후 아직 읽은 방이 없습니다.', duration: s => Math.floor(s / 60) + '분 ' + s % 60 + '초',
    noNights: '아직 예약 수집 기록이 없습니다.', historyError: '야간 기록을 읽지 못했습니다. 상태 폴더의 읽기 권한을 확인하세요.',
    corrupt: '야간 기록이 손상됐습니다. 다음 예약 수집부터 새로 기록합니다.',
    listLoadStep: '릴레이가 실행 중인지, 주소가 맞는지 확인한 뒤 대화방 탭을 다시 여세요.',
    listError: '대화방 목록을 불러오지 못했습니다. ',
    scanOperation: '목록 갱신', partialNight: '완료 (일부 실패)', allFailed: '완료 (전체 실패)',
    unreachable: '릴레이에 연결할 수 없습니다. 릴레이가 실행 중인지, 접속 주소와 포트가 맞는지 확인하세요.',
    testDisabled: '전송이 꺼져 있습니다. 전송을 허용하려면 config.yaml에서 send.enabled를 true로 바꾸고 릴레이를 재시작하세요. 대기 중인 전송에도 적용됩니다.',
    captureFailed: '파일을 저장하지 못했습니다. 카카오톡의 저장 창과 다운로드 폴더를 확인하세요.',
    unauthorized: '인증이 거부됐습니다. 화면 하단에서 토큰 파일 또는 ui.token 설정을 확인해 다시 입력하세요.',
    managedRequired: '수집할 방이 관리 목록에 없습니다. 대화방 탭에서 관리 여부를 확인하고 설정을 저장하세요.',
    outboundDenied: '이 방에 전송할 권한이 없습니다. 대화방 탭에서 전송 허용 여부를 확인하세요.',
    invalidSend: '전송 요청의 형식과 필수 항목을 확인하세요. 텍스트만 전송할 수 있습니다.',
    filesCorrupt: '파일 수집 기록을 읽을 수 없습니다. 상태 폴더를 확인하세요. 다음 수집부터 새로 기록합니다.',
    tabReadFailed: '드라이버 설치 상태와 손쉬운 사용 권한을 확인한 뒤 다시 시도하세요.',
    tabReplyInvalid: '릴레이와 드라이버를 함께 업데이트하세요.',
    selectChats: '카카오톡에서 채팅(Chats)을 선택하세요.',
    get unknownTab() { return this.selectChats + ' 현재 카카오톡 버전은 아직 지원되지 않을 수 있습니다.'; },
    storage: '저장소에 접근하지 못했습니다. 폴더 권한과 남은 공간을 확인하세요.',
    signIn: '카카오톡에 로그인한 뒤 채팅 탭을 여세요.', unlock: '카카오톡 잠금을 해제하세요.',
    selfChat: '나와의 채팅 이름과 전송 권한을 설정에서 확인하세요.',
    causes: {
      dialog_left_open: '대화상자가 열려 있습니다. 카카오톡에서 직접 확인하세요.',
      dialog_open: '카카오톡에 열린 대화상자를 닫으세요. 닫으면 수집이 자동으로 재개됩니다.',
      expand_mismatch: '원문이 미리보기와 다릅니다. 카카오톡에서 내용을 확인하세요.',
      expand_uncertain: '원문을 확인하지 못했습니다. 카카오톡에서 전체 내용을 확인하세요.',
      send_unverified: '전송 여부가 불분명합니다. 다시 보내기 전에 대화방을 확인하세요.',
      unsupported: '지원하지 않는 작업입니다. 도우미 버전을 확인하세요.',
      window_not_ready: '창이 준비되지 않았습니다. 카카오톡 채팅 탭을 확인하세요.',
      driver_down: '도우미가 응답하지 않습니다. 릴레이 로그를 확인하세요.',
      timeout: '응답 시간이 초과됐습니다. 작업 결과를 먼저 확인하세요.',

      open_window_shared_title: '이름이 같은 창이 열려 있습니다. 같은 이름의 대화창을 모두 닫고 선택한 방을 다시 수집하세요.',
      several_rows: '같은 이름의 방이 여러 개입니다. 유형을 지정하거나 카카오톡에서 이름을 바꾸세요.',
      shared_title_at_cycle_start: '수집 시작 시 같은 이름의 방이 있었습니다. 유형을 지정하거나 방 이름을 바꾸세요.',
      unreadable_rows: '일부 방 이름을 읽지 못했습니다. 다음 수집 결과를 확인하세요.',
      unreadable_kind: '대화방 유형을 읽지 못했습니다. 다음 수집 결과를 확인하세요.',
      list_unreadable: '대화방 목록을 읽지 못했습니다. 카카오톡 채팅 탭을 확인하세요.',
      row_moved: '목록에서 방 위치가 바뀌었습니다. 다음 수집 때 다시 시도합니다.',
      search_miss: '일치하는 방이 없습니다. 이름과 유형을 확인하고 이름을 변경하거나 수집을 끄세요.',
      read_failed: '대화를 읽지 못했습니다. 카카오톡 창과 릴레이 로그를 확인하세요.',
      message_storage_failed: '메시지를 저장하거나 기존 파일을 확인하지 못했습니다. 폴더 권한과 남은 공간, 파일 충돌 여부를 확인하세요. 다음 수집 때 다시 시도합니다.',
      not_frontmost: '다른 앱이 앞에 있습니다. 자동 재시도가 계속 실패하면 해당 앱을 닫으세요.',
      refused_other: '안전하게 방을 선택할 수 없습니다. 카카오톡 창과 로그를 확인하세요.',
      ambiguous: '대화방을 구별할 수 없습니다. 이름과 유형을 확인하세요.',
      search_active: '검색이 열려 있습니다. 카카오톡 검색을 닫으세요.',
      refused: '작업이 거부됐습니다. 대화방과 권한을 확인하세요.',
      focus_fail: '창을 활성화하지 못했습니다. 카카오톡을 앞으로 가져오세요.',
      automation_busy: '다른 작업이 진행 중입니다. 끝날 때까지 기다리세요.',
      rename_pending: '이름 변경이 저장됐습니다. 저장소 접근 권한을 복구하고 릴레이를 재시작하세요. 완료 전에는 config.yaml을 수정하지 마세요.',
      scan_failed: '목록을 읽지 못했습니다. 카카오톡과 자동화 권한을 확인하세요.',
      persistence_failed: '저장하지 못했습니다. 저장소 접근 권한과 최신 설정을 확인하세요.',
      operation_interrupted: '작업이 중단됐습니다. 최신 저장 설정을 확인하세요.',
      mutation_outcome_unknown: '응답을 확인할 수 없습니다. 저장된 설정을 확인하세요.',
      rename_refused: '이름을 바꾸지 못했습니다. 새 이름과 대화방 유형을 확인하세요.',
      kind_conflict: '등록한 유형과 다릅니다. 기존 등록 정보를 확인하세요.',
      invalid_name: '대화방 이름을 1~200자로 입력하세요.',
      invalid_priority: '우선순위는 높음, 보통, 낮음 중에서 선택하세요.',
      photo_review_required: photoReview,
      review_photo_pending: photoReview,
      file_confirmation_pending: '카카오톡에서 파일 저장 여부를 먼저 선택하세요.',
      registry_unavailable: '대화방 목록을 읽지 못했습니다. rooms/rooms.json의 읽기 권한과 내용을 복구한 뒤 다시 시도하세요.',
      registry_inconsistent: '설정과 관리 목록이 다릅니다. 관리 목록을 복구하세요.',
      driver_unavailable: '도우미를 찾을 수 없습니다. 소스 폴더에서 helpers/agent-kakao-driver/build.sh --no-install 실행 후 helpers/agent-kakao-driver/target/agent-kakao-driver를 릴레이 실행 파일 옆에 복사하세요.',
      window_unavailable: '대화방 목록을 열 수 없습니다. 카카오톡을 확인하세요.',
      ambiguous_room: '같은 이름의 방이 있습니다. 유형을 지정하거나 이름을 바꾸세요.',
      stale_read: '이전 대화 내용이 남아 있습니다. 카카오톡 창을 확인하세요.',
      wrong_room: '다른 방이 열렸습니다. 대화방 이름과 유형을 확인하세요.',
      permission_or_accessibility: '접근할 수 없습니다. 손쉬운 사용과 자동화 권한을 확인하세요.',
      validation_refused: '대화방을 확인하지 못했습니다. 정확한 이름과 유형을 확인하세요.',
      rollback_failed: '이전 설정을 복구하지 못했습니다. 최신 저장 설정을 확인하세요.',
      revision_required: '저장 전에 최신 설정을 불러오세요.',
      revision_conflict: '저장된 설정이 바뀌었습니다. 최신 설정과 변경 사항을 비교하세요.',
      invalid_room: '등록되지 않은 방입니다. 먼저 등록하세요.',
      sending_disabled: '전송이 꺼져 있습니다. 기존 전송 권한을 유지하세요.',
      files_disabled: '전체 파일 다운로드와 방 수집이 켜져 있어야 새로 허용할 수 있습니다.',
    },
  };

  function label(value) {
    return Object.hasOwn(ko, value) && typeof ko[value] === 'string' ? ko[value] : ko.unknown;
  }

  function causeText(code) {
    const key = String(code).toLowerCase();
    return Object.hasOwn(ko.causes, key) ? code + ' · ' + ko.causes[key] : String(code);
  }

  function resultLabel(outcome, failed, read) {
    if (outcome !== 'completed' || !failed) return label(outcome);
    return read === 0 ? ko.allFailed : ko.partialNight;
  }

  function manualResponse(data, httpStatus, detail) {
    if (data?.queued === true && typeof data.operation_id === 'string' && data.operation_id &&
        Array.isArray(data.rooms) && data.rooms.length) {
      return { id: data.operation_id, message: ko.manualQueued(data.rooms.length) };
    }
    const rejected = httpStatus >= 400 && httpStatus < 500;
    return { message: [rejected ? ko.manualRejected : ko.manualUnknown, detail].filter(Boolean).join('\n') };
  }

  // Only the acknowledged ID identifies this tab's run. Global idle flags,
  // scheduled summaries and the error log cannot prove a manual outcome.
  function manualNote(id, status) {
    if (!id) return ko.manualUnavailable;
    const active = status?.manual_active;
    if (active?.id === id) {
      if (active.state === 'queued') return ko.manualQueued(active.selected);
      if (active.state === 'running') return ko.manualRunning + ' · ' + ko.manualCounts(active);
      return ko.manualUnavailable;
    }
    const op = status?.last_manual;
    if (op?.id !== id) return ko.manualUnavailable;
    const counts = ' · ' + ko.manualCounts(op);
    if (op.state === 'failed_to_start') {
      return ko.manualStartFailed + counts + '\n' + diagnostic(op.error, null, ko.manualCheck);
    }
    if (!op.cycle_id) return ko.manualUnavailable;
    if (op.state === 'completed' && op.selected > 0 && op.attempted === op.selected && op.failed === 0) {
      return ko.manualCompleted + counts;
    }
    if (op.state !== 'blocked' && op.state !== 'partial') return ko.manualUnavailable;
    const title = op.state === 'blocked' ? ko.manualBlocked :
      op.failed === op.selected ? ko.manualFailed : ko.manualPartial;
    return [title + counts, diagnostic(op.error)].filter(Boolean).join('\n');
  }

  // Classify the payload, never a room name or arbitrary words in the log.
  function explanation(raw) {
    // The log adds a timestamp, api() prefixes plain errors with the HTTP
    // status, and the outbox wraps driver failures. Keep raw intact for display.
    if (/^401\b/.test(raw)) return ko.unauthorized;
    const text = raw.replace(/^\d{4}-\d\d-\d\dT\S+ /, '')
      .replace(/^[45]\d\d /, '').replace(/^send failed: /, '');
    if (/^files .*: \d+ file\(s\) failed to capture$/.test(text)) return ko.captureFailed;
    const payload = text.replace(/^(?:read failed for |files ).*: (?=(?:agent|maru)-kakao-driver |driver refused: |the driver |\[)/, '');
    const driver = payload.replace(/^(?:driver refused|the driver failed|the driver could not focus KakaoTalk): /, '')
      .replace(/^(?:agent|maru)-kakao-driver [a-z-]+: /, '');
    const tag = driver.match(/^(?:\[([A-Z][A-Z0-9_]+)\]|([a-zA-Z]+_[a-zA-Z0-9_]+)\b)/);
    const code = tag && (tag[1] || tag[2]);
    if (code && Object.hasOwn(ko.causes, code.toLowerCase())) return causeText(code);
    if (/^(?:agent|maru)-kakao-driver is not granted Accessibility/.test(text)) return ko.accessDenied;
    if (/^KakaoTalk is locked/.test(text)) return ko.unlock;
    if (/^KakaoTalk shows its login form/.test(text)) return ko.signIn;
    if (/^(KakaoTalk is not running|running, |launched, )/.test(text)) return ko.openKakao;
    if (/^(?:agent|maru)-kakao-driver not installed/.test(text)) return ko.causes.driver_unavailable;
    if (text.startsWith('chats-tab guard') && text.includes('[DIALOG_OPEN]')) return causeText('DIALOG_OPEN');
    if (/^chats-tab guard/.test(text)) return /-1743|assistive access|signal: 9/.test(text) ? ko.automationDenied : ko.openKakao;
    if (text === 'send test blocked: send.enabled is false') return ko.testDisabled;
    if (/^send test blocked: .* is ambiguous/.test(text)) return ko.causes.ambiguous_room;
    if (/^send test blocked: (kakao.self_chat|self chat|expected)/.test(text)) return ko.selfChat;
    if (text.startsWith('Photo review pending.')) return photoReview;
    if (text.startsWith('Room rename committed but installation is incomplete')) return ko.causes.rename_pending;
    if (/^(no managed rooms|room ".*" is not a managed room)$/.test(text)) return ko.managedRequired;
    if (/^(registration|rename|scan|save) operation \S+ is in progress/.test(text)) return ko.causes.automation_busy;
    if (text.startsWith('files.json in the state folder is not usable')) return ko.filesCorrupt;
    if (/^Cannot read the KakaoTalk tab[.](?: |$)/.test(text)) return ko.tabReadFailed;
    if (text.startsWith('Unrecognized tab reply.')) return ko.tabReplyInvalid;
    if (text.startsWith('Cannot identify the regular chat list.')) return ko.unknownTab;
    if (text.startsWith('OpenChat is selected.') || text.startsWith('Could not switch tabs.') ||
        /^KakaoTalk is still not on the Chats tab\b/.test(text)) return ko.selectChats;
    if (/^Cannot (read|load) rooms\/rooms[.]json/.test(text)) return ko.causes.registry_unavailable;
    if (/^(cannot (read|persist|open|write)|permission denied|no space left)/i.test(text)) return ko.storage;
    if (/^chat '.*' is (?:not|no longer) in the (?:enabled )?send_allowed allowlist(?:; not sent)?$/.test(text)) return ko.outboundDenied;
    if (/^chat '.*' is ambiguous in the fresh chats scan/.test(text)) return ko.causes.ambiguous_room;
    if (/^chat '.*' not found in the fresh chats scan/.test(text)) return ko.causes.search_miss;
    if (/^chat '.*' cannot be re-resolved: the fresh chats scan failed/.test(text)) return ko.causes.scan_failed;
    if (text.startsWith('the relay stopped in the middle of this send:')) return ko.causes.send_unverified;
    if (/^(malformed request json:|schema is not kakao-send|missing request id|missing chat|request has no text|attachments are not supported)/.test(text)) return ko.invalidSend;
    if (/^(collection cycle in progress|another room operation is in progress|automation is busy)/.test(text)) return ko.causes.automation_busy;
    if (/^the driver opened .* instead of /.test(payload)) return ko.causes.wrong_room;
    return '';
  }

  function diagnostic(value, code, fallback = '') {
    const raw = String(value ?? '');
    const hint = code ? causeText(code) : explanation(raw);
    if (fallback && (!hint || hint === code)) {
      return [explanation(raw) || fallback, code, raw].filter(Boolean).join('\n');
    }
    return hint && raw && hint !== raw ? hint + '\n' + raw : hint || raw;
  }

  function queueNotice(state) {
    if (state === 'ok') return '';
    if (state === 'empty') return '목록이 비어 있습니다.';
    if (state === 'partial') return '일부 항목을 읽지 못했습니다. 동기화 상태와 파일을 확인하세요.';
    return '목록을 확인할 수 없습니다. 동기화 폴더와 읽기 권한을 확인하세요.';
  }

  // The API marks only validated final receipts. Older replies and missing
  // evidence cannot establish success, even if they contain a truthy flag.
  function receipt(row) {
    const result = row?.result;
    const state = row?.receipt_state;
    if (typeof result?.sent_at === 'string' && Number.isFinite(Date.parse(result.sent_at))) {
      if (state === 'success' && result.ok === true && result.error === null) {
        return { label: ko.successful, detail: '' };
      }
      if (result.ok === false && typeof result.error === 'string' && result.error.trim()) {
        if (state === 'unverified') return { label: '전송 여부 불명', detail: diagnostic(result.error, 'send_unverified') };
        if (state === 'failure') return { label: ko.failed, detail: diagnostic(result.error) };
      }
    }
    return { label: '결과 확인 불가', detail: '전송 기록을 확인할 수 없습니다. 카카오톡 대화방을 직접 확인하세요.' };
  }

  // Older relays had no configurable zone and always ran in Korea.
  let clock;
  let clockZone;
  function localDateTime(ms, zone = 'Asia/Seoul') {
    if (clockZone !== zone) {
      try {
        clock = new Intl.DateTimeFormat('en-US', {
          timeZone: zone, hourCycle: 'h23',
          year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
        });
      } catch (_) {
        // A browser with an older zone database cannot infer these dates.
        return null;
      }
      clockZone = zone;
    }
    const fields = Object.fromEntries(clock.formatToParts(ms).map(part => [part.type, part.value]));
    return fields.year + '-' + fields.month + '-' + fields.day + ' ' + fields.hour + ':' + fields.minute;
  }

  function shortTime(value, now = Date.now(), zone) {
    if (!value) return '';
    if (/^\d{4}-\d\d-\d\d$/.test(value)) {
      const year = localDateTime(now, zone)?.slice(0, 4);
      return value.slice(0, 4) === year ? value.slice(5) : value;
    }
    const ts = Date.parse(value);
    return Number.isFinite(ts) ? (localDateTime(ts, zone)?.slice(5) ?? value) : value;
  }

  // Rooms to act on first, then rooms with news, then the rest. A blocked
  // room is listed even when the last cycle did not try it, unless its
  // collection was turned off since. An unanswered Save is listed until it is
  // answered, collection on or off: `files_awaiting` of a room counts only the
  // presses of one cycle, while no file is collected there until the answer.
  function rooms(status) {
    const blockers = new Map((status.room_blockers || []).filter((b) => b.chat).map((b) => [b.chat, b]));
    const waiting = new Map();
    for (const file of status.files_awaiting_confirmation || []) waiting.set(file.room, (waiting.get(file.room) || 0) + 1);
    const counts = new Map((status.room_counts || []).map((count) => [count.chat, count]));
    const rows = [];
    for (const chat of new Set([...counts.keys(), ...blockers.keys(), ...waiting.keys()])) {
      const awaiting = waiting.get(chat) || 0;
      const off = blockers.has(chat) && blockers.get(chat).managed === false;
      if (off && !awaiting) continue;
      const blocker = off ? null : blockers.get(chat) || null;
      const count = counts.get(chat) || { chat, tried: false };
      const error = off ? null : count.error || (blocker && blocker.detail) || null;
      const wait = awaiting ? ko.wait(awaiting) : null;
      const reason = diagnostic(error, blocker?.cause);
      rows.push({ ...count, blocker, error, awaiting, problem: [reason, wait].filter(Boolean).join('\n') });
    }
    const blocked = rows.filter((row) => row.problem || row.blocker || row.files_failed > 0 || row.files_awaiting > 0);
    const rank = (row) => (row.blocker && row.blocker.escalated ? 1e6 : 0) + ((row.blocker && row.blocker.count) || 0);
    blocked.sort((a, b) => rank(b) - rank(a));
    const rest = rows.filter((row) => !blocked.includes(row));
    const hasNews = (row) => row.new > 0 || row.files > 0 || row.truncated;
    const news = rest.filter(hasNews).sort((a, b) => b.new - a.new);
    return { blocked, news, unchanged: rest.filter((row) => !hasNews(row)) };
  }

  // Why no room is listed. `room_counts` is empty from a cycle's start until
  // its first room, and after a cycle that blocked before one.
  function emptyText(status, unchanged) {
    if (unchanged) return ko.noNews;
    return status.last_cycle_summary ? ko.noResults : ko.noReads;
  }

  // The last collecting cycle, or after a restart the last recorded night. A
  // newer night that did not complete is `missed`: the totals are older.
  function summary(status) {
    const cycle = status.last_cycle_summary;
    // History records the latest outcome even if no room was attempted.
    // Only a daily schedule groups retries of the same run.
    const night = status.nights?.at(-1);
    const daily = status.schedule?.mode === 'daily';
    if (cycle) {
      // The summary carries no start time. Reconstruct the local start date
      // used by record_night, including cycles that finish after midnight.
      const end = Date.parse(cycle.finished_at);
      const start = end - cycle.duration_seconds * 1000;
      // A later blocked night changes the warning, not the collecting run's totals.
      let matchingNight;
      if (cycle.kind === 'scheduled' && Number.isFinite(start)) {
        const date = localDateTime(start, status.schedule?.timezone)?.slice(0, 10);
        matchingNight = status.nights?.find(entry => entry.date === date && Date.parse(entry.finished_at) >= end);
      }
      const totals = daily ? matchingNight : null;
      const newer = night && night.outcome !== 'completed' && Date.parse(night.finished_at) > end;
      return {
        missed: newer ? { outcome: night.outcome, at: night.finished_at } : null,
        result: cycle.outcome, bad: cycle.outcome !== 'completed' || cycle.rooms_failed > 0,
        read: cycle.rooms_read, failed: cycle.rooms_failed, truncated: cycle.rooms_truncated ?? null,
        peakTruncated: matchingNight?.peak_rooms_truncated ?? null,
        messages: totals?.new_messages ?? status.last_cycle_new_messages ?? 0,
        files: totals?.files_captured ?? status.last_cycle_files ?? 0,
        duration: ko.duration(totals?.duration_seconds ?? cycle.duration_seconds), at: cycle.finished_at, kind: cycle.kind,
      };
    }
    return night ? {
      missed: null,
      result: night.outcome, bad: night.outcome !== 'completed' || night.rooms_failed > 0,
      read: night.rooms_read, failed: night.rooms_failed, truncated: null,
      peakTruncated: night.peak_rooms_truncated ?? null,
      at: night.finished_at, kind: 'scheduled',
      ...(daily ? { messages: night.new_messages, files: night.files_captured,
        duration: ko.duration(night.duration_seconds) } : {}),
    } : null;
  }

  // The last 14 local dates up to today, from the first recorded night on. A
  // date without a cycle is a gap worth seeing, except today: it may be ahead.
  function nights(recorded, now, zone) {
    // Step through calendar labels. Local days can be 23 or 25 hours.
    const today = Date.parse(localDateTime(now, zone)?.slice(0, 10));
    if (!Number.isFinite(today)) return [];
    const byDate = new Map((recorded || []).map((night) => [night.date, night]));
    const first = recorded && recorded.length ? recorded[0].date : null;
    const days = [];
    for (let back = 0; first && days.length < 14 && back < 15; back++) {
      const date = new Date(today - back * 86400e3).toISOString().slice(0, 10);
      if (date < first) break;
      const night = byDate.get(date);
      if (!night && back === 0) continue;
      const state = !night ? 'none' : night.outcome !== 'completed' ? night.outcome : night.rooms_failed > 0 ? 'failed' : 'ok';
      days.unshift({ date, state, night: night || null, peakTruncated: night?.peak_rooms_truncated ?? null });
    }
    return days;
  }

  // Why the strip is empty. A history that cannot be read is not an empty one.
  function nightsEmptyText(status) {
    if (!status.nights_error) return ko.noNights;
    const hint = status.nights_error.includes('not usable') ? ko.corrupt : ko.historyError;
    return hint + '\n' + status.nights_error;
  }

  return { ko, queueNotice, receipt, label, resultLabel, manualResponse, manualNote, causeText, diagnostic, shortTime, rooms, emptyText, summary, nights, nightsEmptyText };
});
