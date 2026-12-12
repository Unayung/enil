//! 給「認得 kitty graphics、但不認得 unicode placeholder」的終端機（目前是 rex）用。
//!
//! ratatui-image 的 kitty 協定只有 placeholder 一種畫法：傳一次圖（`a=T,U=1` 虛擬放置），
//! 之後每一列寫成一串 U+10EEEE＋組合字元，全塞進該列第一格。終端機不懂 placeholder
//! 就是一整片豆腐。
//!
//! 這裡不改 ratatui-image，而是在每一幀畫完、送出之前改寫 buffer：認出那些格子，
//! 換成直接放置（`a=p`）—— 每列一個 placement，裁成該列那一條（`x,y,w,h`，原尺寸不縮放，
//! 因為 ratatui-image 已經按字格像素大小縮好了）。這一幀沒畫到的 placement，畫完後刪掉。
//!
//! placement id ＝ 世代 × 1024 ＋ 列 ＋ 1。同一張圖重傳（StatefulImage 換尺寸會重傳同一個 id）
//! 世代就加一，讓每一列的格子內容都變 —— 否則 ratatui 的 diff 認為沒變就不重送，
//! 重傳時被清掉的那些列就消失了。

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Mutex;

use ratatui::buffer::Buffer;

const PLACEHOLDER: char = '\u{10EEEE}';
const MARK: &str = "\x1b[s\x1b[38;2;";

struct State {
    /// 一格的像素大小（寬、高），picker 問來的。
    cell: (u32, u32),
    /// 圖片 id → 像素寬高，從傳圖序列的 `s=`、`v=` 讀。
    dims: HashMap<u32, (u32, u32)>,
    /// 圖片 id → 世代，每看到一次傳圖就加一。
    gens: HashMap<u32, u32>,
    /// 上一幀畫了哪些 (圖片 id, placement id)。
    prev: HashSet<(u32, u32)>,
    /// 等著送出的刪除序列。
    pending: String,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// 打開改寫。`cell` 是字格像素大小（picker.font_size()）。
pub fn enable(cell: (u16, u16)) {
    *STATE.lock().unwrap() = Some(State {
        cell: (u32::from(cell.0.max(1)), u32::from(cell.1.max(1))),
        dims: HashMap::new(),
        gens: HashMap::new(),
        prev: HashSet::new(),
        pending: String::new(),
    });
}

/// 在 `term.draw` 的閉包最後呼叫：把 placeholder 格子換成直接放置。沒 enable 就什麼都不做。
pub fn rewrite(buf: &mut Buffer) {
    let mut guard = STATE.lock().unwrap();
    let Some(st) = guard.as_mut() else { return };
    let mut now = HashSet::new();
    for cell in buf.content.iter_mut() {
        let sym = cell.symbol();
        if !sym.contains(MARK) {
            continue;
        }
        if let Some(out) = convert(st, sym, &mut now) {
            cell.set_symbol(&out);
        }
    }
    for (id, p) in st.prev.difference(&now) {
        st.pending.push_str(&format!("\x1b_Ga=d,d=i,i={id},p={p},q=2\x1b\\"));
    }
    st.prev = now;
}

/// 在 `term.draw` 回來之後呼叫：送出這一幀不再出現的 placement 的刪除序列。
pub fn flush() {
    let mut guard = STATE.lock().unwrap();
    let Some(st) = guard.as_mut() else { return };
    if st.pending.is_empty() {
        return;
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(st.pending.as_bytes());
    let _ = out.flush();
    st.pending.clear();
}

/// 離開前把放置全部刪掉（圖檔資料也一起，`d=A`）。
pub fn clear_all() {
    if STATE.lock().unwrap().is_none() {
        return;
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\");
    let _ = out.flush();
}

/// 一格的內容 → 改寫後的內容。認不出來回 None（保持原樣）。
fn convert(st: &mut State, sym: &str, now: &mut HashSet<(u32, u32)>) -> Option<String> {
    let at = sym.find(MARK)?;
    let (transmit, rest) = sym.split_at(at);
    let rest = &rest[MARK.len()..];

    // fg 顏色是 id 的低 24 位元：R;G;Bm
    let m = rest.find('m')?;
    let rgb: Vec<u32> = rest[..m].split(';').map(|v| v.parse().ok()).collect::<Option<_>>()?;
    let [r, g, b] = rgb[..] else { return None };
    let mut chars = rest[m + 1..].chars();
    if chars.next()? != PLACEHOLDER {
        return None;
    }
    let row = diacritic_index(chars.next()?)?;
    let _col = chars.next()?;
    let extra = diacritic_index(chars.next()?)?;
    let id = (extra << 24) | (r << 16) | (g << 8) | b;
    // 寬度 = 第一個 placeholder ＋ 後面接著的那串
    let cols = 1 + chars.take_while(|&c| c == PLACEHOLDER).count() as u32;

    let mut out = String::new();
    if !transmit.is_empty() {
        if let Some((tid, w, h)) = parse_transmit(transmit) {
            st.dims.insert(tid, (w, h));
            *st.gens.entry(tid).or_insert(0) += 1;
        }
        // 只傳圖、不建虛擬放置
        out.push_str(&transmit.replace("a=T,U=1,", "a=t,"));
    }

    let gen_ = st.gens.get(&id).copied().unwrap_or(0) % 4096;
    let p = gen_ * 1024 + row + 1;
    // 先寫一個空白再退回：符號本身要占一格寬，ratatui 才算得對游標位置。
    out.push_str(" \x1b[D");
    let (cw, ch) = st.cell;
    // 用 c=格數、r=1 叫終端機把這一條縮放到剛好填滿這一列的格子。不能用原尺寸：rex 回報的
    // 字格像素高比實際畫的格子矮（行距），原尺寸放會每列只占上半截、中間一條條空隙。
    // 來源框一律取滿一格（w=cols×cw、h=ch），最後一列不滿一格時超出圖片的部分是空的，
    // 這樣縮放比例每列都一樣，不會把最後那半條拉長。
    match st.dims.get(&id) {
        Some(&(_, ih)) if row * ch >= ih => {
            out.push_str("\x1b[C");
            return Some(out);
        }
        Some(_) => {
            let (y, w) = (row * ch, cols * cw);
            out.push_str(&format!(
                "\x1b_Ga=p,i={id},p={p},x=0,y={y},w={w},h={ch},c={cols},r=1,C=1,q=2\x1b\\"
            ));
        }
        // 不知道尺寸（理論上不會發生）：只在第一列放整張
        None if row == 0 => out.push_str(&format!("\x1b_Ga=p,i={id},p={p},C=1,q=2\x1b\\")),
        None => {
            out.push_str("\x1b[C");
            return Some(out);
        }
    }
    out.push_str("\x1b[C");
    now.insert((id, p));
    Some(out)
}

/// 傳圖序列第一塊：`_Gq=2,i={id},a=T,U=1,f=32,t=d,s={w},v={h},`
fn parse_transmit(s: &str) -> Option<(u32, u32, u32)> {
    let head = &s[s.find("_G")? + 2..];
    let head = &head[..head.find(';')?];
    let mut id = None;
    let mut w = None;
    let mut h = None;
    for kv in head.split(',') {
        match kv.split_once('=') {
            Some(("i", v)) => id = v.parse().ok(),
            Some(("s", v)) => w = v.parse().ok(),
            Some(("v", v)) => h = v.parse().ok(),
            _ => {}
        }
    }
    Some((id?, w?, h?))
}

fn diacritic_index(c: char) -> Option<u32> {
    DIACRITICS.iter().position(|&d| d == c).map(|i| i as u32)
}

/// 抄自 ratatui-image（kitty 官方的 rowcolumn-diacritics.txt）。
static DIACRITICS: [char; 297] = [
    '\u{305}',
    '\u{30D}',
    '\u{30E}',
    '\u{310}',
    '\u{312}',
    '\u{33D}',
    '\u{33E}',
    '\u{33F}',
    '\u{346}',
    '\u{34A}',
    '\u{34B}',
    '\u{34C}',
    '\u{350}',
    '\u{351}',
    '\u{352}',
    '\u{357}',
    '\u{35B}',
    '\u{363}',
    '\u{364}',
    '\u{365}',
    '\u{366}',
    '\u{367}',
    '\u{368}',
    '\u{369}',
    '\u{36A}',
    '\u{36B}',
    '\u{36C}',
    '\u{36D}',
    '\u{36E}',
    '\u{36F}',
    '\u{483}',
    '\u{484}',
    '\u{485}',
    '\u{486}',
    '\u{487}',
    '\u{592}',
    '\u{593}',
    '\u{594}',
    '\u{595}',
    '\u{597}',
    '\u{598}',
    '\u{599}',
    '\u{59C}',
    '\u{59D}',
    '\u{59E}',
    '\u{59F}',
    '\u{5A0}',
    '\u{5A1}',
    '\u{5A8}',
    '\u{5A9}',
    '\u{5AB}',
    '\u{5AC}',
    '\u{5AF}',
    '\u{5C4}',
    '\u{610}',
    '\u{611}',
    '\u{612}',
    '\u{613}',
    '\u{614}',
    '\u{615}',
    '\u{616}',
    '\u{617}',
    '\u{657}',
    '\u{658}',
    '\u{659}',
    '\u{65A}',
    '\u{65B}',
    '\u{65D}',
    '\u{65E}',
    '\u{6D6}',
    '\u{6D7}',
    '\u{6D8}',
    '\u{6D9}',
    '\u{6DA}',
    '\u{6DB}',
    '\u{6DC}',
    '\u{6DF}',
    '\u{6E0}',
    '\u{6E1}',
    '\u{6E2}',
    '\u{6E4}',
    '\u{6E7}',
    '\u{6E8}',
    '\u{6EB}',
    '\u{6EC}',
    '\u{730}',
    '\u{732}',
    '\u{733}',
    '\u{735}',
    '\u{736}',
    '\u{73A}',
    '\u{73D}',
    '\u{73F}',
    '\u{740}',
    '\u{741}',
    '\u{743}',
    '\u{745}',
    '\u{747}',
    '\u{749}',
    '\u{74A}',
    '\u{7EB}',
    '\u{7EC}',
    '\u{7ED}',
    '\u{7EE}',
    '\u{7EF}',
    '\u{7F0}',
    '\u{7F1}',
    '\u{7F3}',
    '\u{816}',
    '\u{817}',
    '\u{818}',
    '\u{819}',
    '\u{81B}',
    '\u{81C}',
    '\u{81D}',
    '\u{81E}',
    '\u{81F}',
    '\u{820}',
    '\u{821}',
    '\u{822}',
    '\u{823}',
    '\u{825}',
    '\u{826}',
    '\u{827}',
    '\u{829}',
    '\u{82A}',
    '\u{82B}',
    '\u{82C}',
    '\u{82D}',
    '\u{951}',
    '\u{953}',
    '\u{954}',
    '\u{F82}',
    '\u{F83}',
    '\u{F86}',
    '\u{F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            cell: (10, 20),
            dims: HashMap::new(),
            gens: HashMap::new(),
            prev: HashSet::new(),
            pending: String::new(),
        }
    }

    /// ratatui-image 產生的一列：id 0x01_0203_04（extra=1, rgb=2,3,4），第 `row` 列，寬 3 格。
    fn row_sym(row: usize, transmit: &str) -> String {
        format!(
            "{transmit}\x1b[s\x1b[38;2;2;3;4m{PLACEHOLDER}{}{}{}{PLACEHOLDER}{PLACEHOLDER}\x1b[u\x1b[2C\x1b[1B",
            DIACRITICS[row], DIACRITICS[0], DIACRITICS[1]
        )
    }

    const ID: u32 = 0x0102_0304;

    #[test]
    fn transmits_without_virtual_placement_and_crops_rows() {
        let mut st = state();
        let mut now = HashSet::new();
        let tx = format!("\x1b_Gq=2,i={ID},a=T,U=1,f=32,t=d,s=30,v=45,m=0;AAAA\x1b\\");
        let out = convert(&mut st, &row_sym(0, &tx), &mut now).unwrap();
        assert!(out.contains(&format!("i={ID},a=t,f=32")));
        assert!(!out.contains("U=1"));
        assert!(out.contains(&format!("a=p,i={ID},p=1025,x=0,y=0,w=30,h=20,c=3,r=1,")));

        // 第三列只剩 5 像素高，來源框照樣取滿一格，縮放比例才跟其他列一樣
        let out = convert(&mut st, &row_sym(2, ""), &mut now).unwrap();
        assert!(out.contains("p=1027,x=0,y=40,w=30,h=20,c=3,r=1,"));
        assert_eq!(now.len(), 2);
    }

    #[test]
    fn retransmit_bumps_generation() {
        let mut st = state();
        let mut now = HashSet::new();
        let tx = format!("\x1b_Gq=2,i={ID},a=T,U=1,f=32,t=d,s=30,v=40,m=0;AAAA\x1b\\");
        convert(&mut st, &row_sym(0, &tx), &mut now).unwrap();
        let out = convert(&mut st, &row_sym(0, &tx), &mut now).unwrap();
        assert!(out.contains("p=2049,"));
    }

    #[test]
    fn deletes_placements_that_disappear() {
        *STATE.lock().unwrap() = Some(state());
        let area = ratatui::layout::Rect::new(0, 0, 4, 2);
        let mut buf = Buffer::empty(area);
        let tx = format!("\x1b_Gq=2,i={ID},a=T,U=1,f=32,t=d,s=30,v=40,m=0;AAAA\x1b\\");
        buf[(0, 0)].set_symbol(&row_sym(0, &tx));
        buf[(0, 1)].set_symbol(&row_sym(1, ""));
        rewrite(&mut buf);
        assert!(STATE.lock().unwrap().as_ref().unwrap().pending.is_empty());

        let mut buf = Buffer::empty(area);
        buf[(0, 0)].set_symbol(&row_sym(0, ""));
        rewrite(&mut buf);
        let pending = STATE.lock().unwrap().as_ref().unwrap().pending.clone();
        assert_eq!(pending, format!("\x1b_Ga=d,d=i,i={ID},p=1026,q=2\x1b\\"));
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn leaves_other_cells_alone() {
        let mut st = state();
        assert!(convert(&mut st, "hello", &mut HashSet::new()).is_none());
    }
}
