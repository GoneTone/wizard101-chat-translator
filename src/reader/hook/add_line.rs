//! 收訊端：hook 遊戲的 ChatBox::AddLine，把每次呼叫寫進環形緩衝。
//!
//! stub 在遊戲執行緒上執行，錯一個位元組就會讓遊戲當掉。

use super::cave::{HookError, MODULE, SimpleHook, StubArena};
use crate::game::memory::{MemError, ProcessMemory, decode_utf16le};
use crate::game::pattern;
use crate::reader::chat_tabs::MAX_BROADCAST_RECORDS;
use crate::util::hex;

/// 環形緩衝的槽位數。
pub const SLOTS: u64 = 256;
/// 每個槽位的大小。
pub const SLOT_SIZE: u64 = 0x800;
/// 緩衝開頭的 u64 累計呼叫數，槽位從其後開始。
pub const HEADER: u64 = 0x40;
/// 槽位內文字的起點。
pub const DATA_OFF: u64 = 0x30;
/// 每則最多複製的 UTF-16 字元數。
pub const MAX_CHARS: u64 = (SLOT_SIZE - DATA_OFF) / 2;

/// 從函式開頭到 `lea rbp,[rsp-disp32]` 的穩定特徵；`lea` 之後的堆疊大小與暫存器存取順序會隨編譯改變，不在其中。
pub const ANCHOR_PATTERN: &str = concat!(
    r"(?:[\x44\x48\x4C]\x89[\x44\x4C\x54\x5C\x64\x6C\x74\x7C]\x24.)*",
    r"(?:[\x40\x41]?[\x50-\x57]){1,8}",
    r"\x48\x8D\xAC\x24....",
    r".{0,96}?\x83[\xF8-\xFF]\x05\x7C",
    // 聊天行緩衝的欄位位移會隨改版挪動（1.620 起 0x848 → 0x850），只認 add／mov r64,[r64+0x8xx] 的形狀。
    r".{0,40}?\x48[\x03\x8B][\x80-\xBF].\x08\x00\x00",
);

/// 解析函式開頭所需讀取的位元組數。
pub const PROLOGUE_READ: usize = 48;

/// 找目前分頁 `cmp` 時讀取的函式本體上限。
pub const BODY_READ: usize = 0x2000;

/// 定位並解碼後的跳轉點。
pub struct AddLineSite {
    /// 跳轉點位址（被覆寫的 `lea rbp,[rsp-disp32]` 起點）。
    pub jump: u64,
    /// 函式開頭的 push 數，決定 stub 內回傳位址的位移。
    pub pushes: u8,
    /// 被覆寫的 8 bytes 原指令。
    pub original: [u8; 8],
    /// ChatBox 內「目前分頁編號」的偏移。
    pub cur_tab_offset: u64,
}

/// 從 AddLine 本體（到第一組 `CC CC` 填充為止）取唯一一條 `cmp r32,[r64+disp32]` 的位移，即目前分頁偏移。
///
/// 零條或多條都回錯誤；SIB 定址（disp32 不在固定位置）與位移 ≥ 0x10000（錯位讀到的雜訊，不可能是欄位）的不算。
pub fn decode_cur_tab_offset(body: &[u8]) -> Result<u64, String> {
    let end = body
        .windows(2)
        .position(|w| w == [0xCC, 0xCC])
        .unwrap_or(body.len());
    let body = &body[..end];
    let hits: Vec<(usize, u64)> = (0..body.len())
        .filter_map(|at| match body[at..] {
            [0x3B, modrm @ 0x80..=0xBF, a, b, 0, 0, ..] if modrm & 7 != 4 => {
                Some((at, u64::from(u16::from_le_bytes([a, b]))))
            }
            _ => None,
        })
        .collect();
    match hits[..] {
        [(_, disp)] => Ok(disp),
        _ => Err(format!(
            "expected one current-tab cmp in {end:#x} bytes, found {} at {:x?}",
            hits.len(),
            hits.iter().map(|&(at, _)| at).collect::<Vec<_>>()
        )),
    }
}

/// 解析函式開頭，回傳（push 數, `lea` 在 bytes 內的位移）；`lea` 之前出現其他指令就回錯誤。
pub fn decode_prologue(bytes: &[u8]) -> Result<(u8, usize), String> {
    let mut at = 0;
    // 存暫存器到 home 空間：REX 89 ModRM(rsp 相對) 24 disp8，只寫記憶體、不改暫存器
    while let [
        0x44 | 0x48 | 0x4C,
        0x89,
        0x44 | 0x4C | 0x54 | 0x5C | 0x64 | 0x6C | 0x74 | 0x7C,
        0x24,
        _,
        ..,
    ] = bytes[at..]
    {
        at += 5;
    }
    let mut pushes = 0u8;
    while pushes < 8 {
        match bytes[at..] {
            [0x40 | 0x41, 0x50..=0x57, ..] => at += 2,
            [0x50..=0x57, ..] => at += 1,
            _ => break,
        }
        pushes += 1;
    }
    if pushes == 0 {
        return Err(format!("no push found at offset {at}"));
    }
    match bytes[at..] {
        [0x48, 0x8D, 0xAC, 0x24, _, _, _, _, ..] => Ok((pushes, at)),
        [b, ..] => Err(format!("unexpected byte {b:#04x} at offset {at}")),
        [] => Err(format!("prologue ends at offset {at} without lea")),
    }
}

/// 掃描並解碼跳轉點；位址未 16 對齊或開頭解析失敗回 [`HookError::Mismatch`]。
pub fn locate(mem: &dyn ProcessMemory) -> Result<AddLineSite, HookError> {
    let addr = pattern::scan(mem, MODULE, ANCHOR_PATTERN)?;
    let bytes = mem.read(addr, PROLOGUE_READ)?;
    if !addr.is_multiple_of(16) {
        return Err(HookError::Mismatch(format!(
            "AddLine match at {addr:#x} is not 16-byte aligned (bytes={})",
            hex(&bytes)
        )));
    }
    let (pushes, lea) = decode_prologue(&bytes).map_err(|why| {
        HookError::Mismatch(format!(
            "AddLine at {addr:#x}: {why} (bytes={})",
            hex(&bytes)
        ))
    })?;
    let cur_tab_offset = decode_cur_tab_offset(&mem.read(addr, BODY_READ)?)
        .map_err(|why| HookError::Mismatch(format!("AddLine at {addr:#x}: {why}")))?;
    Ok(AddLineSite {
        jump: addr + lea as u64,
        pushes,
        original: bytes[lea..lea + 8].try_into().expect("slice of 8"),
        cur_tab_offset,
    })
}

/// 依 push 數與原指令組出 stub（不含回跳）；push 數超過 8 會 panic。
pub fn stub_for(ring: u64, site: &AddLineSite) -> Vec<u8> {
    // 超過 8 個 push 時 disp8 會變負數或溢位
    assert!(site.pushes <= 8, "pushes={} exceeds 8", site.pushes);
    let q = ring.to_le_bytes();
    let d = |v: u64| (v as u32).to_le_bytes();
    // 函式的 push 加上 stub 自己的 7 個 push（含 pushfq）
    let ret_off = 8 * site.pushes + 0x38;
    [
        &site.original[..], // 原指令 lea rbp,[rsp-disp32]
        &[0x9C, 0x50, 0x51, 0x56, 0x57, 0x41, 0x51, 0x41, 0x52], // pushfq; push rax,rcx,rsi,rdi,r9,r10
        &[0x4C, 0x8B, 0x4C, 0x24, ret_off], // mov r9,[rsp+ret_off]  return address
        &[0x48, 0xB8],                      // mov rax,ring       counter
        &q,
        &[0x4C, 0x8B, 0x10], // mov r10,[rax]
        &[0x49, 0xFF, 0xC2], // inc r10            seq (1-based)
        &[0x4C, 0x89, 0x10], // mov [rax],r10
        &[0x4C, 0x89, 0xD0], // mov rax,r10
        &[0x48, 0xFF, 0xC8], // dec rax
        &[0x25],             // and eax,imm32 (imm8 form sign-extends 0xFF)
        &d(SLOTS - 1),
        &[0x48, 0xC1, 0xE0, 0x0B], // shl rax,11         * SLOT_SIZE
        &[0x48, 0x05],             // add rax,HEADER
        &d(HEADER),
        &[0x48, 0xBF], // mov rdi,ring
        &q,
        &[0x48, 0x01, 0xC7], // add rdi,rax        rdi = slot
        &[0x48, 0xC7, 0x07, 0x00, 0x00, 0x00, 0x00], // mov qword [rdi],0  slot busy
        &[0x4C, 0x89, 0x4F, 0x08], // mov [rdi+8],r9
        &[0x48, 0x89, 0x4F, 0x10], // mov [rdi+10],rcx   this
        &[0x44, 0x89, 0x47, 0x18], // mov [rdi+18],r8d   tab
        &[0x48, 0x8B, 0x4A, 0x10], // mov rcx,[rdx+10]   wstring size
        &[0x89, 0x4F, 0x20], // mov [rdi+20],ecx   original length
        &[0x48, 0x81, 0xF9], // cmp rcx,MAX_CHARS
        &d(MAX_CHARS),
        &[0x76, 0x05], // jbe +5
        &[0xB9],       // mov ecx,MAX_CHARS
        &d(MAX_CHARS),
        &[0x89, 0x4F, 0x1C],                 // mov [rdi+1C],ecx   copied length
        &[0x48, 0x89, 0xD6],                 // mov rsi,rdx        SSO buffer
        &[0x48, 0x83, 0x7A, 0x18, 0x08],     // cmp qword [rdx+18],8  capacity
        &[0x72, 0x03],                       // jb +3
        &[0x48, 0x8B, 0x32],                 // mov rsi,[rdx]      heap buffer
        &[0x48, 0x83, 0xC7, DATA_OFF as u8], // add rdi,DATA_OFF
        &[0xFC],                             // cld
        &[0x66, 0xF3, 0xA5],                 // rep movsw
        &[0x48, 0xBF],                       // mov rdi,ring
        &q,
        &[0x48, 0x01, 0xC7],                                     // add rdi,rax
        &[0x4C, 0x89, 0x17], // mov [rdi],r10      publish seq last
        &[0x41, 0x5A, 0x41, 0x59, 0x5F, 0x5E, 0x59, 0x58, 0x9D], // pop r10,r9,rdi,rsi,rcx,rax; popfq
    ]
    .concat()
}

const ADD_LINE: SimpleHook = SimpleHook {
    instruction_length: 8,
    noops: 3,
    stub_size: 256,
    export_size: (HEADER + SLOTS * SLOT_SIZE) as usize,
    // 不釋放 ring：還原跳轉點的瞬間，遊戲執行緒可能還在 stub 內寫入
    free_export: false,
};

/// 把每次 ChatBox::AddLine 呼叫的（序號, 回傳位址, this, 分頁, 內容）寫進環形緩衝。
pub struct AddLineHook {
    jump: u64,
    ring: u64,
}

impl AddLineHook {
    /// 掛上並登記到 stub 區（由 [`StubArena::uninstall_with`] 解除，環形緩衝刻意不釋放）。
    pub fn install(
        mem: &dyn ProcessMemory,
        arena: &mut StubArena,
        site: &AddLineSite,
    ) -> Result<Self, HookError> {
        let ring = ADD_LINE.install(mem, arena, site.jump, |ring| stub_for(ring, site))?;
        Ok(Self {
            jump: site.jump,
            ring,
        })
    }

    /// 被改成跳轉的 `ChatBox::AddLine` 開頭位址。
    pub fn jump_addr(&self) -> u64 {
        self.jump
    }

    /// 環形緩衝的位址。
    pub fn ring_addr(&self) -> u64 {
        self.ring
    }
}

/// 一次 AddLine 呼叫；`copied < length`（UTF-16 字元數）代表內容被截斷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRecord {
    pub seq: u64,
    /// 呼叫端的回傳位址。
    pub ret: u64,
    pub this: u64,
    pub tab: u32,
    pub copied: u32,
    pub length: u32,
    pub text: String,
}

/// 一輪讀取結果；`lost` 是本輪確定讀不到（已被覆寫）的記錄數。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingRead {
    pub records: Vec<HookRecord>,
    pub last_seq: u64,
    pub lost: u64,
}

/// 解碼一個槽位：`bytes` 是 0x30 bytes 標頭加其後的 UTF-16LE 內容（缺的部分視為 0 或空）。
pub fn decode_record(bytes: &[u8]) -> HookRecord {
    let mut head = [0u8; DATA_OFF as usize];
    let n = bytes.len().min(head.len());
    head[..n].copy_from_slice(&bytes[..n]);
    let u64_at = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("8 bytes"));
    let u32_at = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().expect("4 bytes"));
    HookRecord {
        seq: u64_at(0),
        ret: u64_at(8),
        this: u64_at(0x10),
        tab: u32_at(0x18),
        copied: u32_at(0x1C),
        length: u32_at(0x20),
        text: decode_utf16le(bytes.get(DATA_OFF as usize..).unwrap_or_default()),
    }
}

/// 讀出序號 `last_seq` 之後的新記錄。
pub fn read_ring(
    mem: &dyn ProcessMemory,
    ring: u64,
    mut last_seq: u64,
) -> Result<RingRead, MemError> {
    let count = mem.read_u64(ring)?;
    let mut lost = 0;
    if count.saturating_sub(last_seq) > SLOTS {
        lost += count - last_seq - SLOTS;
        last_seq = count - SLOTS;
    }
    let mut records = Vec::new();
    while last_seq < count {
        let seq = last_seq + 1;
        let slot = ring + HEADER + ((seq - 1) % SLOTS) * SLOT_SIZE;
        let mut bytes = mem.read(slot, DATA_OFF as usize)?;
        let head = decode_record(&bytes);
        // 0＝寫入中；更舊的序號＝stub 已更新累計數、還沒清槽，都是下一輪再讀
        if head.seq < seq {
            break;
        }
        last_seq = seq;
        if head.seq > seq {
            lost += 1;
            continue;
        }
        // 讀到一半被覆寫的槽位 copied 可能是垃圾，先夾在 stub 的複製上限內
        let chars = u64::from(head.copied).min(MAX_CHARS);
        if chars > 0 {
            bytes.extend(mem.read(slot + DATA_OFF, chars as usize * 2)?);
        }
        if mem.read_u64(slot)? != seq {
            lost += 1;
            continue;
        }
        records.push(decode_record(&bytes));
    }
    Ok(RingRead {
        records,
        last_seq,
        lost,
    })
}

fn continues_broadcast(run: &[HookRecord], rec: &HookRecord) -> bool {
    let Some(prev) = run.last() else {
        return false;
    };
    if rec.seq != prev.seq + 1 || rec.text != prev.text {
        return false;
    }
    if run.len() < 4 {
        rec.tab as usize == run.len()
    } else {
        rec.tab > prev.tab.max(4)
    }
}

/// 把伺服器廣播（連號、同字、分頁 0,1,2,3 再接遞增的頻道分頁）收斂成一組，回傳（分頁組, 代表記錄）。
pub fn group_broadcasts(records: &[HookRecord]) -> Vec<(Vec<u32>, HookRecord)> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < records.len() {
        let mut run = 1;
        if records[i].tab == 0 {
            while i + run < records.len()
                && continues_broadcast(&records[i..i + run], &records[i + run])
            {
                run += 1;
            }
        }
        if run < 4 {
            run = 1;
        }
        let tabs = records[i..i + run].iter().map(|r| r.tab).collect();
        groups.push((tabs, records[i].clone()));
        i += run;
    }
    groups
}

/// 結尾若是廣播的開頭（連號、同字、分頁 0 起；含已湊滿 4 筆但還可能接頻道分頁者）回傳其筆數，否則 0。
pub fn pending_broadcast(records: &[HookRecord]) -> usize {
    for n in (2..=records.len().min(MAX_BROADCAST_RECORDS)).rev() {
        let tail = &records[records.len() - n..];
        if tail[0].tab == 0 && (1..n).all(|i| continues_broadcast(&tail[..i], &tail[i])) {
            return n;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_EXECUTE_READ};

    use super::*;
    use crate::game::memory::{FakeMemory, Region};

    fn unhex(s: &str) -> Vec<u8> {
        crate::util::unhex(s).unwrap()
    }

    const NEW_BUILD: &str = concat!(
        "48895c2420",
        "5556574154415541564157",
        "488dac24e0feffff",
        "4881ec20020000",
        "488b051240c302",
        "4833c4",
        "48898518010000",
        "4489442458",
        "48895588",
        "488bf9",
        "48895590",
        "4183f805",
        "7c14",
        "4963f0",
        "4883ee05",
        "48c1e605",
        "4803b148080000",
    );
    const V1_620_BUILD: &str = concat!(
        "48895c2420",
        "5556574154415541564157",
        "488dac24e0feffff",
        "4881ec20020000",
        "488b05f2a0c302",
        "4833c4",
        "48898518010000",
        "4489442458",
        "48895588",
        "488bf9",
        "48895590",
        "4183f805",
        "7c14",
        "4963f0",
        "4883ee05",
        "48c1e605",
        "4803b150080000",
    );
    const NOV12_BUILD: &str = concat!(
        "40555657415441554156415748",
        "8dac24d0feffff",
        "4881ecc0020000",
        "48c7442440feffffff",
        "48899c2410030000",
        "488b050a0a0a0a",
        "4833c4",
        "4889850a0a0a0a",
        "4d63f0",
        "4c8bea",
        "4889542440",
        "488bf9",
        "4889542448",
        "33db",
        "895c2420",
        "4183fe057c0a",
        "90909090",
        "4803b148080000",
    );

    fn memory_with(base: u64, bytes: &[u8]) -> FakeMemory {
        let mem = FakeMemory::new();
        mem.add_module(MODULE, 0x1_4000_0000);
        mem.add_region(
            MODULE,
            Region {
                base: base & !0xF,
                size: BODY_READ + 0x10,
                protect: PAGE_EXECUTE_READ,
                state: MEM_COMMIT,
            },
        );
        mem.set_bytes(base & !0xF, &[0; BODY_READ + 0x10]);
        mem.set_bytes(base, bytes);
        mem
    }

    #[test]
    fn pattern_matches_every_build_from_function_start() {
        let re = pattern::compile(ANCHOR_PATTERN).unwrap();
        for hex in [NEW_BUILD, V1_620_BUILD, NOV12_BUILD] {
            let bytes = [&[0xCC; 16][..], &unhex(hex)].concat();
            assert_eq!(re.find(&bytes).unwrap().start(), 16, "{hex}");
        }
    }

    #[test]
    fn decode_prologue_counts_pushes_and_finds_lea() {
        assert_eq!(decode_prologue(&unhex(NEW_BUILD)).unwrap(), (7, 16));
        assert_eq!(decode_prologue(&unhex(NOV12_BUILD)).unwrap(), (7, 12));
    }

    #[test]
    fn decode_prologue_rejects_other_instructions_before_lea() {
        // push rbp; mov rbp,rcx; lea：push 與 lea 之間混入會改暫存器的指令
        assert!(decode_prologue(&unhex("554889cd488dac24e0feffff")).is_err());
        assert!(decode_prologue(&unhex("48895c2420488dac24e0feffff")).is_err());
    }

    #[test]
    fn decode_prologue_rejects_malformed_prologues() {
        for bad in [
            "555555555555555555488dac24e0feffff", // 9 個 push
            "5548895c2420488dac24e0feffff",       // push 之後才存暫存器
            "55488dac24e0",                       // lea 被截斷
            "48895c24",                           // 存暫存器被截斷
            "",
            "554855488dac24e0feffff", // push 前的 REX 不是 40／41
        ] {
            assert!(decode_prologue(&unhex(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn stub_return_offset_follows_push_count() {
        let mut site = AddLineSite {
            jump: 0,
            pushes: 7,
            original: unhex("488dac24e0feffff").try_into().unwrap(),
            cur_tab_offset: 0,
        };
        let stub = stub_for(0x3000_0000, &site);
        assert_eq!(&stub[..8], &site.original);
        assert_eq!(&stub[17..22], &[0x4C, 0x8B, 0x4C, 0x24, 0x70]);
        site.pushes = 5;
        let five = stub_for(0x3000_0000, &site);
        assert_eq!(five[21], 0x60);
        assert_eq!((&five[..21], &five[22..]), (&stub[..21], &stub[22..]));
        site.pushes = 8;
        assert_eq!(stub_for(0x3000_0000, &site)[21], 0x78);
    }

    #[test]
    fn locate_rejects_unaligned_match() {
        let mem = memory_with(0x1_4075_8CF8, &body_with(&[CUR_TAB_CMP]));
        let Err(HookError::Mismatch(msg)) = locate(&mem) else {
            panic!("expected Mismatch");
        };
        assert!(msg.contains("not 16-byte aligned"), "{msg}");
        assert!(
            msg.contains("0x140758cf8") && msg.contains(&V1_620_BUILD[..2 * PROLOGUE_READ]),
            "{msg}"
        );
    }

    #[test]
    fn prologue_accepts_r12_and_32_bit_saves() {
        let re = pattern::compile(ANCHOR_PATTERN).unwrap();
        // mov [rsp+18],r12；mov [rsp+18],r8d
        for save in ["4c89642418", "4489442418"] {
            let bytes = unhex(&format!("{save}{}", &NEW_BUILD[10..]));
            let padded = [&[0xCC; 16][..], &bytes].concat();
            assert_eq!(re.find(&padded).unwrap().start(), 16, "{save}");
            assert_eq!(decode_prologue(&bytes).unwrap(), (7, 16), "{save}");
        }
    }

    #[test]
    #[should_panic]
    fn stub_refuses_push_counts_that_overflow_disp8() {
        let site = AddLineSite {
            jump: 0,
            pushes: 9,
            original: unhex("488dac24e0feffff").try_into().unwrap(),
            cur_tab_offset: 0,
        };
        stub_for(0x3000_0000, &site);
    }

    #[test]
    fn locate_returns_lea_address_and_pushes() {
        let mem = memory_with(0x1_4075_8CF0, &body_with(&[CUR_TAB_CMP]));
        let site = locate(&mem).unwrap();
        assert_eq!((site.jump, site.pushes), (0x1_4075_8D00, 7));
        assert_eq!(site.original.to_vec(), unhex("488dac24e0feffff"));
        assert_eq!(site.cur_tab_offset, 0x7A8);
    }

    #[test]
    fn locate_rejects_a_body_without_the_tab_cmp() {
        let mem = memory_with(0x1_4075_8CF0, &body_with(&[]));
        let Err(HookError::Mismatch(msg)) = locate(&mem) else {
            panic!("expected Mismatch");
        };
        assert!(msg.contains("0x140758cf0"), "{msg}");
    }

    /// 1.620 的 cmp r15d,[rdi+0x7A8]。
    const CUR_TAB_CMP: &str = "443bbfa8070000";

    /// 1.620 開頭樣本，後接各條 cmp（前有填充、後有 jne）與結尾填充；填充之後的不算。
    fn body_with(cmps: &[&str]) -> Vec<u8> {
        let mut body = unhex(V1_620_BUILD);
        for cmp in cmps {
            body.extend([0x90; 16]);
            body.extend(unhex(cmp));
            body.extend([0x75, 0x31]);
        }
        body.extend([0xCC, 0xCC]);
        body.extend(unhex("443bbf10080000"));
        body
    }

    #[test]
    fn cur_tab_offset_comes_from_the_only_cmp() {
        assert_eq!(decode_cur_tab_offset(&body_with(&[CUR_TAB_CMP])), Ok(0x7A8));
    }

    #[test]
    fn cur_tab_offset_rejects_zero_or_many() {
        assert!(decode_cur_tab_offset(&body_with(&[])).is_err());
        let two = decode_cur_tab_offset(&body_with(&[CUR_TAB_CMP, "3b81b0070000"]));
        assert!(
            two.as_ref().is_err_and(|why| why.contains("found 2")),
            "{two:?}"
        );
    }

    #[test]
    fn cur_tab_offset_ignores_displacements_too_large_for_a_field() {
        // 錯位讀到的 3B 9D 加上 call 的 rel32 之類，位移大到不可能是欄位
        assert_eq!(
            decode_cur_tab_offset(&body_with(&["3b9d78563412", CUR_TAB_CMP])),
            Ok(0x7A8)
        );
    }

    #[test]
    fn cur_tab_offset_skips_sib_operands() {
        // cmp eax,[rsp+0x7A0] 帶 SIB，disp32 不在固定位置
        assert_eq!(
            decode_cur_tab_offset(&body_with(&["3b8424a0070000", CUR_TAB_CMP])),
            Ok(0x7A8)
        );
    }
}
