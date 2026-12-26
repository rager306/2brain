//! Delta-varint [`PostingBlock`] storage, zero-alloc [`PositionCursor`] merge walk,
//! and document slot metadata (0 I/O, 0 `unsafe`, Miri-clean).

#[derive(Clone, Copy, Debug)]
pub(crate) struct Posting<const N: usize> {
    pub(crate) doc: u32,
    pub(crate) tf: [u16; N],
}

#[derive(Clone, Debug)]
pub(crate) struct PostingBlock<const N: usize> {
    bytes: Vec<u8>,
}

impl<const N: usize> PostingBlock<N> {
    pub(crate) fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub(crate) fn posting_count(&self) -> usize {
        self.header().0
    }

    fn header(&self) -> (usize, u32) {
        if self.bytes.is_empty() {
            return (0, 0);
        }
        let mut at = 0;
        let count = read_varint(&self.bytes, &mut at) as usize;
        let last = read_varint(&self.bytes, &mut at);
        (count, last)
    }

    fn header_len(&self) -> usize {
        if self.bytes.is_empty() {
            return 0;
        }
        let mut at = 0;
        read_varint(&self.bytes, &mut at);
        read_varint(&self.bytes, &mut at);
        at
    }

    pub(crate) fn postings(&self) -> Postings<'_, N> {
        Postings {
            walk: PostingWalk::new(&self.bytes),
        }
    }

    pub(crate) fn for_each_shared(
        &self,
        other: &Self,
        mut visit: impl FnMut(u32, [u16; N], PositionCursor<'_>, [u16; N], PositionCursor<'_>),
    ) {
        let mut left = PostingWalk::<N>::new(&self.bytes);
        let mut right = PostingWalk::<N>::new(&other.bytes);
        let mut left_entry = left.next_entry();
        let mut right_entry = right.next_entry();
        while let (Some((left_doc, left_tf, left_at)), Some((right_doc, right_tf, right_at))) =
            (left_entry, right_entry)
        {
            match left_doc.cmp(&right_doc) {
                std::cmp::Ordering::Less => left_entry = left.next_entry(),
                std::cmp::Ordering::Greater => right_entry = right.next_entry(),
                std::cmp::Ordering::Equal => {
                    visit(
                        left_doc,
                        left_tf,
                        PositionCursor::new(&self.bytes, left_at),
                        right_tf,
                        PositionCursor::new(&other.bytes, right_at),
                    );
                    left_entry = left.next_entry();
                    right_entry = right.next_entry();
                }
            }
        }
    }

    pub(crate) fn insert(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        if count == 0 || doc > last {
            self.append(doc, tf, positions);
        } else {
            self.rebuild_insert(doc, tf, positions);
        }
    }

    fn append(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        let header_len = self.header_len();
        let mut header = Vec::with_capacity(8);
        put_varint(
            &mut header,
            u32::try_from(count).unwrap_or(u32::MAX).saturating_add(1),
        );
        put_varint(&mut header, doc);
        if header.len() == header_len {
            self.bytes[..header_len].copy_from_slice(&header);
        } else {
            let mut bytes = Vec::with_capacity(header.len() + self.bytes.len() - header_len);
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(&self.bytes[header_len..]);
            self.bytes = bytes;
        }
        self.bytes
            .reserve_exact(posting_len(last, doc, &tf, positions));
        write_posting(&mut self.bytes, last, doc, &tf, positions);
    }

    fn rebuild_insert(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        let mut bytes = Vec::with_capacity(self.bytes.len() + 8);
        put_varint(
            &mut bytes,
            u32::try_from(count).unwrap_or(u32::MAX).saturating_add(1),
        );
        put_varint(&mut bytes, last.max(doc));
        let mut prev = 0;
        let mut placed = false;
        let mut decoded: [Vec<u32>; N] = std::array::from_fn(|_| Vec::new());
        let mut walk: PostingWalk<'_, N> = PostingWalk::new(&self.bytes);
        while let Some(posting) = walk.next_posting(Some(&mut decoded)) {
            debug_assert!(
                posting.doc != doc,
                "a document is removed before it is added"
            );
            if !placed && posting.doc > doc {
                write_posting(&mut bytes, prev, doc, &tf, positions);
                prev = doc;
                placed = true;
            }
            write_posting(&mut bytes, prev, posting.doc, &posting.tf, &decoded);
            prev = posting.doc;
        }
        if !placed {
            write_posting(&mut bytes, prev, doc, &tf, positions);
        }
        bytes.shrink_to_fit();
        self.bytes = bytes;
    }

    pub(crate) fn remove(&mut self, doc: u32) {
        let (count, _) = self.header();
        if count == 0 {
            return;
        }
        let mut body = Vec::new();
        let mut prev = 0;
        let mut last = 0;
        let mut kept = 0u32;
        let mut decoded: [Vec<u32>; N] = std::array::from_fn(|_| Vec::new());
        let mut walk: PostingWalk<'_, N> = PostingWalk::new(&self.bytes);
        while let Some(posting) = walk.next_posting(Some(&mut decoded)) {
            if posting.doc == doc {
                continue;
            }
            write_posting(&mut body, prev, posting.doc, &posting.tf, &decoded);
            prev = posting.doc;
            last = posting.doc;
            kept += 1;
        }
        if kept == 0 {
            self.bytes = Vec::new();
            return;
        }
        let mut bytes = Vec::with_capacity(body.len() + 8);
        put_varint(&mut bytes, kept);
        put_varint(&mut bytes, last);
        bytes.extend_from_slice(&body);
        bytes.shrink_to_fit();
        self.bytes = bytes;
    }
}

pub(crate) struct Postings<'a, const N: usize> {
    walk: PostingWalk<'a, N>,
}

impl<const N: usize> Iterator for Postings<'_, N> {
    type Item = Posting<N>;

    fn next(&mut self) -> Option<Posting<N>> {
        self.walk.next_posting(None)
    }
}

struct PostingWalk<'a, const N: usize> {
    bytes: &'a [u8],
    at: usize,
    remaining: usize,
    doc: u32,
}

impl<'a, const N: usize> PostingWalk<'a, N> {
    fn new(bytes: &'a [u8]) -> Self {
        if bytes.is_empty() {
            return Self {
                bytes,
                at: 0,
                remaining: 0,
                doc: 0,
            };
        }
        let mut at = 0;
        let count = read_varint(bytes, &mut at) as usize;
        let _last = read_varint(bytes, &mut at);
        Self {
            bytes,
            at,
            remaining: count,
            doc: 0,
        }
    }

    fn next_posting(&mut self, positions: Option<&mut [Vec<u32>; N]>) -> Option<Posting<N>> {
        let (doc, tf, position_at) = self.next_entry()?;
        if let Some(decoded) = positions {
            let mut at = position_at;
            for (field, &frequency) in tf.iter().enumerate() {
                decoded[field].clear();
                let mut position = 0;
                for _ in 0..frequency {
                    position += read_varint(self.bytes, &mut at);
                    decoded[field].push(position);
                }
            }
        }
        Some(Posting { doc, tf })
    }

    fn next_entry(&mut self) -> Option<(u32, [u16; N], usize)> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.doc += read_varint(self.bytes, &mut self.at);
        let tf: [u16; N] = std::array::from_fn(|_| {
            u16::try_from(read_varint(self.bytes, &mut self.at)).unwrap_or(u16::MAX)
        });
        let position_at = self.at;
        for _ in 0..position_count(&tf) {
            skip_varint(self.bytes, &mut self.at);
        }
        Some((self.doc, tf, position_at))
    }
}

pub(crate) struct PositionCursor<'a> {
    bytes: &'a [u8],
    at: usize,
    remaining: u32,
    position: u32,
}

impl<'a> PositionCursor<'a> {
    fn new(bytes: &'a [u8], at: usize) -> Self {
        Self {
            bytes,
            at,
            remaining: 0,
            position: 0,
        }
    }

    pub(crate) fn begin(&mut self, occurrences: u32) {
        self.remaining = occurrences;
        self.position = 0;
    }

    fn next(&mut self) -> Option<u32> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.position += read_varint(self.bytes, &mut self.at);
        Some(self.position)
    }

    fn skip_run(&mut self) {
        while self.next().is_some() {}
    }
}

pub(crate) fn min_gap(
    left: &mut PositionCursor<'_>,
    right: &mut PositionCursor<'_>,
) -> Option<u32> {
    let mut left_at = left.next()?;
    let mut right_at = right.next()?;
    let mut best = u32::MAX;
    loop {
        best = best.min(left_at.abs_diff(right_at));
        if best <= 1 {
            break;
        }
        if left_at <= right_at {
            match left.next() {
                Some(position) => left_at = position,
                None => break,
            }
        } else {
            match right.next() {
                Some(position) => right_at = position,
                None => break,
            }
        }
    }
    left.skip_run();
    right.skip_run();
    Some(best)
}

fn position_count<const N: usize>(tf: &[u16; N]) -> u32 {
    tf.iter().map(|&frequency| u32::from(frequency)).sum()
}

fn put_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    out.push(value.to_le_bytes()[0]);
}

fn skip_varint(bytes: &[u8], at: &mut usize) {
    while bytes[*at] & 0x80 != 0 {
        *at += 1;
    }
    *at += 1;
}

fn read_varint(bytes: &[u8], at: &mut usize) -> u32 {
    let mut value = 0u32;
    let mut shift = 0;
    loop {
        let byte = bytes[*at];
        *at += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

fn varint_len(mut value: u32) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

fn write_posting<const N: usize>(
    out: &mut Vec<u8>,
    prev_doc: u32,
    doc: u32,
    tf: &[u16; N],
    positions: &[Vec<u32>; N],
) {
    put_varint(out, doc - prev_doc);
    for &frequency in tf {
        put_varint(out, u32::from(frequency));
    }
    for (field, &frequency) in tf.iter().enumerate() {
        let mut prev_position = 0;
        for &position in positions[field].iter().take(frequency as usize) {
            put_varint(out, position - prev_position);
            prev_position = position;
        }
    }
}

fn posting_len<const N: usize>(
    prev_doc: u32,
    doc: u32,
    tf: &[u16; N],
    positions: &[Vec<u32>; N],
) -> usize {
    let mut len = varint_len(doc - prev_doc);
    for &frequency in tf {
        len += varint_len(u32::from(frequency));
    }
    for (field, &frequency) in tf.iter().enumerate() {
        let mut prev_position = 0;
        for &position in positions[field].iter().take(frequency as usize) {
            len += varint_len(position - prev_position);
            prev_position = position;
        }
    }
    len
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DocSlot<const N: usize> {
    pub(crate) lens: [u32; N],
    pub(crate) alive: bool,
}

impl<const N: usize> DocSlot<N> {
    pub(crate) fn empty() -> Self {
        Self {
            lens: [0; N],
            alive: false,
        }
    }
}
