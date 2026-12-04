# T9 USB 재열거 실측 + EINTR 재시도 예산 (2026-11-27)

## 확정된 실측 (Pro, T9 = /dev/disk5s1)

`PSSD T9` (시리얼 S73ZNS0X101461Y)가 **USB-C 직결(허브 없음)** 인데도 간헐 재열거한다.
storagekitd 로그의 `09C1602E-01D8-4391-80CA-414C1D1CAA21` addDisappearedDisk/addAppearedDisk 쌍:

| 시각 | 단절 |
|---|---|
| 11-21 09:06:40 -> 09:06:54 | 14s |
| 11-22 18:41:05 -> 18:41:18 | 13s |
| 11-24 21:34:09 -> 21:34:17 | 8s |
| 11-24 21:34:21 -> 21:34:32 | 11s |
| 11-27 08:22:00 -> 08:22:12 | 12s |
| 11-27 08:28:19 -> 08:28:33 | 14s |
| 11-27 08:33:01 -> 08:33:08 | 7s |

7일간 4일·7회. **7~14초** 단절. disksleep 0, SMART Verified, 허브 없음 -> SSD 브리지 자체의 간헐 재열거.
08:22-08:33 창의 다발은 DMG 강제 언마운트 실험이 겹친 것. 하드웨어 교체는 정당한 선택지.

## 수정 (미커밋, 1파일 12+/1-)

src-tauri/src/ssh/worktree.rs worktree_list_script POSIX:
`Unable to read current working directory` / `Interrupted system call` 한정 재시도.
예산 **15회 · sleep 1 = 약 14초**, 호출자 bounded_output_with_limit(30s) 내.

검증(실행 증거):
- shim 경계: 14회 실패까지 rc=0 흡수 / 15회부터 rc=128 원문 전파
- 대조군(수정 전): 1회 실패로 즉시 rc=128
- 원격 vultr-build cargo test --features desktop --lib ssh::worktree: **25 passed / 0 failed**

## 배지 경로 확정 (중요)

Air 사이드바 SSH 프로젝트의 워크트리 목록 경로:
ui/src/state/inactiveProjectWorktrees.ts:259 (kind==="ssh") -> services.listWorktrees
-> ui/src/lib/tauri.ts:426 cmd_worktree_list
-> src-tauri/src/ipc/worktree.rs:104 cmd_worktree_list -> ssh::projects::is_remote 분기
-> crate::ssh::worktree::list_remote (worktree.rs:581)
-> **worktree_list_script** <- 수정 지점

즉 이 수정은 배지 경로에 실제로 도달한다. 실패 시 listingFailures -> project-worktrees-unavailable 배지.

단, remote/workspace_api.rs:651 project()의 Availability 판정(metadata/read_dir/canonicalize)은
**pairedDaemon 전용 별도 경로**이며 이번 수정과 무관. T9의 tailscale:nmA1CXhcWr11CNTRL 1건이 그쪽.

## 빌드 호스트 메모

- vultr-build: sccache 불가 -> RUSTC_WRAPPER= 필수. ghostty 핀은 리비전마다 다름
  (efe756869 -> 0d3ac625e, f50ff9dd6 -> 83fb95624). 체크아웃 리비전에 맞춰 교정할 것.
- 원격 클론은 로컬보다 뒤일 수 있음. 파일 단독 scp는 base 불일치로 컴파일 오류를 낸다
  (direct::use_master 미존재 사례). 반드시 로컬 HEAD로 체크아웃 후 적용.

