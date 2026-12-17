//! Java `.class` constant-pool rewriter and a BD-J RegisterAccess shim.
//!
//! BD-J titles call `org.bluray.system.RegisterAccess` for PSR 20 (region) and
//! PSR 19 (country). Rewriting those UTF-8 constants to `com/z/v` sends the
//! calls to a tiny class we embed. The shim forwards `getInstance`, `getGPR`,
//! `setGPR`, and every `getPSR` other than 19/20 to the real class, and
//! returns the spoofed values for those two registers.
//!
//! The shim itself is class-file major version 47 (Java 1.3), which BD-J
//! players accept. Its own constant-pool reference to `RegisterAccess` is
//! never rewritten.

const SLASH_NAME: &[u8] = b"org/bluray/system/RegisterAccess";
const DOT_NAME: &[u8] = b"org.bluray.system.RegisterAccess";
const SHIM_SLASH: &[u8] = b"com/z/v";
const SHIM_DOT: &[u8] = b"com.z.v";

#[derive(Debug)]
pub enum ClassError {
    Truncated,
    BadMagic,
    BadTag(u8),
    BadLength,
}

impl std::fmt::Display for ClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClassError::Truncated => write!(f, "truncated class file"),
            ClassError::BadMagic => write!(f, "class file magic is not CAFEBABE"),
            ClassError::BadTag(tag) => write!(f, "unknown constant-pool tag {tag}"),
            ClassError::BadLength => write!(f, "constant-pool length runs past the class file"),
        }
    }
}

#[derive(Debug)]
pub struct Rewrite {
    pub bytes: Vec<u8>,
    /// UTF-8 constants that were changed.
    pub replaced: usize,
    /// `true` when this class is the shim and was left untouched.
    pub skipped_shim: bool,
}

/// Rewrite RegisterAccess names in `class_bytes`.
///
/// Exact pool entries and longer strings (method descriptors, reflection
/// names) are both updated. `com/z/v` is not rewritten, so the shim keeps
/// calling the real `RegisterAccess`.
pub fn rewrite_register_access(class_bytes: &[u8]) -> Result<Rewrite, ClassError> {
    let parsed = parse(class_bytes)?;
    if class_name(&parsed, parsed.this_class)?.as_deref() == Some(SHIM_SLASH) {
        return Ok(Rewrite {
            bytes: class_bytes.to_vec(),
            replaced: 0,
            skipped_shim: true,
        });
    }
    let mut replaced = 0usize;
    let mut pool = parsed.pool;
    for entry in &mut pool {
        let Entry::Utf8(text) = entry else { continue };
        if let Some(next) = rewrite_utf8(text) {
            *text = next;
            replaced += 1;
        }
    }
    if replaced == 0 {
        return Ok(Rewrite {
            bytes: class_bytes.to_vec(),
            replaced: 0,
            skipped_shim: false,
        });
    }
    Ok(Rewrite {
        bytes: write_back(&parsed.header, &pool, parsed.tail),
        replaced,
        skipped_shim: false,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn utf8_strings(class_bytes: &[u8]) -> Result<Vec<Vec<u8>>, ClassError> {
    let parsed = parse(class_bytes)?;
    Ok(parsed
        .pool
        .into_iter()
        .filter_map(|e| match e {
            Entry::Utf8(s) => Some(s),
            Entry::Raw { .. } => None,
        })
        .collect())
}

fn rewrite_utf8(text: &[u8]) -> Option<Vec<u8>> {
    if !contains(text, SLASH_NAME) && !contains(text, DOT_NAME) {
        return None;
    }
    let mut out = replace_all(text, SLASH_NAME, SHIM_SLASH);
    out = replace_all(&out, DOT_NAME, SHIM_DOT);
    Some(out)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn replace_all(hay: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if i + needle.len() <= hay.len() && &hay[i..i + needle.len()] == needle {
            out.extend_from_slice(with);
            i += needle.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

#[derive(Clone)]
enum Entry {
    Utf8(Vec<u8>),
    /// `slots` is 2 for Long and Double, 1 otherwise. `body` is the bytes after the tag.
    Raw {
        tag: u8,
        body: Vec<u8>,
        slots: u16,
    },
}

struct Parsed {
    header: [u8; 8],
    pool: Vec<Entry>,
    this_class: u16,
    tail: Vec<u8>,
}

fn parse(bytes: &[u8]) -> Result<Parsed, ClassError> {
    if bytes.len() < 10 {
        return Err(ClassError::Truncated);
    }
    if bytes[0..4] != [0xca, 0xfe, 0xba, 0xbe] {
        return Err(ClassError::BadMagic);
    }
    let mut header = [0u8; 8];
    header.copy_from_slice(&bytes[0..8]);
    let cp_count = u16::from_be_bytes(bytes[8..10].try_into().unwrap());
    let mut pos = 10usize;
    let mut pool = Vec::new();
    let mut index = 1u16;
    while index < cp_count {
        if pos >= bytes.len() {
            return Err(ClassError::Truncated);
        }
        let tag = bytes[pos];
        let (body_len, slots) = pool_layout(tag)?;
        let body_end = pos.checked_add(1 + body_len).ok_or(ClassError::BadLength)?;
        if tag == 1 {
            if pos + 3 > bytes.len() {
                return Err(ClassError::Truncated);
            }
            let len = u16::from_be_bytes(bytes[pos + 1..pos + 3].try_into().unwrap()) as usize;
            let end = pos.checked_add(3 + len).ok_or(ClassError::BadLength)?;
            if end > bytes.len() {
                return Err(ClassError::Truncated);
            }
            pool.push(Entry::Utf8(bytes[pos + 3..end].to_vec()));
            pos = end;
            index = index.saturating_add(1);
        } else {
            if body_end > bytes.len() {
                return Err(ClassError::Truncated);
            }
            pool.push(Entry::Raw {
                tag,
                body: bytes[pos + 1..body_end].to_vec(),
                slots,
            });
            pos = body_end;
            index = index.saturating_add(slots);
        }
    }
    if pos + 6 > bytes.len() {
        return Err(ClassError::Truncated);
    }
    // access_flags u16, this_class u16, super_class u16
    let this_class = u16::from_be_bytes(bytes[pos + 2..pos + 4].try_into().unwrap());
    Ok(Parsed {
        header,
        pool,
        this_class,
        tail: bytes[pos..].to_vec(),
    })
}

fn pool_layout(tag: u8) -> Result<(usize, u16), ClassError> {
    Ok(match tag {
        1 => (0, 1), // length is inside the entry
        7 | 8 | 16 | 19 | 20 => (2, 1),
        15 => (3, 1),
        3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => (4, 1),
        5 | 6 => (8, 2),
        other => return Err(ClassError::BadTag(other)),
    })
}

fn class_name(parsed: &Parsed, class_index: u16) -> Result<Option<Vec<u8>>, ClassError> {
    let Some(Entry::Raw { tag: 7, body, .. }) = pool_get(&parsed.pool, class_index) else {
        return Ok(None);
    };
    if body.len() != 2 {
        return Err(ClassError::BadLength);
    }
    let name_index = u16::from_be_bytes(body[..2].try_into().unwrap());
    match pool_get(&parsed.pool, name_index) {
        Some(Entry::Utf8(s)) => Ok(Some(s.clone())),
        _ => Ok(None),
    }
}

fn pool_get(pool: &[Entry], index: u16) -> Option<&Entry> {
    if index == 0 {
        return None;
    }
    let mut at = 1u16;
    for entry in pool {
        if at == index {
            return Some(entry);
        }
        at = at.saturating_add(match entry {
            Entry::Utf8(_) => 1,
            Entry::Raw { slots, .. } => *slots,
        });
    }
    None
}

fn write_back(header: &[u8; 8], pool: &[Entry], tail: Vec<u8>) -> Vec<u8> {
    let mut slots = 1u16;
    for entry in pool {
        slots = slots.saturating_add(match entry {
            Entry::Utf8(_) => 1,
            Entry::Raw { slots, .. } => *slots,
        });
    }
    let mut out = Vec::new();
    out.extend_from_slice(header);
    out.extend_from_slice(&slots.to_be_bytes());
    for entry in pool {
        match entry {
            Entry::Utf8(s) => {
                out.push(1);
                let len = u16::try_from(s.len()).unwrap_or(u16::MAX);
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(&s[..len as usize]);
            }
            Entry::Raw { tag, body, .. } => {
                out.push(*tag);
                out.extend_from_slice(body);
            }
        }
    }
    out.extend_from_slice(&tail);
    out
}

/// `com.z.v`, major version 47.
///
/// `country` is the PSR 19 value (ISO 3166-1 alpha-2 in the low 16 bits).
/// `None` forwards PSR 19 to the real register.
pub fn shim_class(region: u32, country: Option<u16>) -> Vec<u8> {
    let mut pool = Pool::default();
    let utf = |p: &mut Pool, s: &str| p.utf8(s);
    let code = utf(&mut pool, "Code");
    let init = utf(&mut pool, "<init>");
    let void_desc = utf(&mut pool, "()V");
    let get_instance = utf(&mut pool, "getInstance");
    let shim_desc = utf(&mut pool, "()Lcom/z/v;");
    let get_psr = utf(&mut pool, "getPSR");
    let get_gpr = utf(&mut pool, "getGPR");
    let int_int = utf(&mut pool, "(I)I");
    let set_gpr = utf(&mut pool, "setGPR");
    let int_int_void = utf(&mut pool, "(II)V");
    let shim_name = utf(&mut pool, "com/z/v");
    let object_name = utf(&mut pool, "java/lang/Object");
    let real_name = utf(&mut pool, "org/bluray/system/RegisterAccess");
    let real_get_instance_desc = utf(&mut pool, "()Lorg/bluray/system/RegisterAccess;");

    let shim_class = pool.class(shim_name);
    let object_class = pool.class(object_name);
    let real_class = pool.class(real_name);
    let init_nat = pool.nat(init, void_desc);
    let object_init = pool.method(object_class, init_nat);
    let shim_init = pool.method(shim_class, init_nat);
    let shim_gi_nat = pool.nat(get_instance, shim_desc);
    let shim_get_instance = pool.method(shim_class, shim_gi_nat);
    let real_gi_nat = pool.nat(get_instance, real_get_instance_desc);
    let real_get_instance = pool.method(real_class, real_gi_nat);
    let psr_nat = pool.nat(get_psr, int_int);
    let real_get_psr = pool.method(real_class, psr_nat);
    let gpr_nat = pool.nat(get_gpr, int_int);
    let real_get_gpr = pool.method(real_class, gpr_nat);
    let set_nat = pool.nat(set_gpr, int_int_void);
    let real_set_gpr = pool.method(real_class, set_nat);

    let init_code = {
        let mut a = Asm::default();
        a.op(0x2a); // aload_0
        a.invokespecial(object_init);
        a.op(0xb1); // return
        a
    };
    let get_instance_code = {
        let mut a = Asm::default();
        a.new_(shim_class);
        a.op(0x59); // dup
        a.invokespecial(shim_init);
        a.op(0xb0); // areturn
        a
    };
    let get_psr_code = psr_code(region, country, real_get_instance, real_get_psr);
    let get_gpr_code = {
        let mut a = Asm::default();
        a.invokestatic(real_get_instance);
        a.op(0x1b); // iload_1
        a.invokevirtual(real_get_gpr);
        a.op(0xac); // ireturn
        a
    };
    let set_gpr_code = {
        let mut a = Asm::default();
        a.invokestatic(real_get_instance);
        a.op(0x1b); // iload_1
        a.op(0x1c); // iload_2
        a.invokevirtual(real_set_gpr);
        a.op(0xb1); // return
        a
    };

    let mut methods = Vec::new();
    methods.extend(method(0x0001, init, void_desc, &init_code, 1, 1, code));
    methods.extend(method(
        0x0009,
        get_instance,
        shim_desc,
        &get_instance_code,
        2,
        0,
        code,
    ));
    methods.extend(method(0x0001, get_psr, int_int, &get_psr_code, 2, 2, code));
    methods.extend(method(0x0001, get_gpr, int_int, &get_gpr_code, 2, 2, code));
    methods.extend(method(
        0x0001,
        set_gpr,
        int_int_void,
        &set_gpr_code,
        3,
        3,
        code,
    ));
    // `shim_get_instance` is referenced so the name stays live if a tool scans refs.
    let _ = shim_get_instance;

    let mut out = Vec::new();
    out.extend_from_slice(&0xCAFEBABEu32.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // minor
    out.extend_from_slice(&47u16.to_be_bytes()); // major: Java 1.3
    pool.write(&mut out);
    out.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
    out.extend_from_slice(&shim_class.to_be_bytes());
    out.extend_from_slice(&object_class.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // interfaces
    out.extend_from_slice(&0u16.to_be_bytes()); // fields
    out.extend_from_slice(&5u16.to_be_bytes());
    out.extend_from_slice(&methods);
    out.extend_from_slice(&0u16.to_be_bytes()); // class attributes
    out
}

fn psr_code(region: u32, country: Option<u16>, get_instance: u16, get_psr: u16) -> Asm {
    let mut a = Asm::default();
    a.op(0x1b); // iload_1
    a.sipush(20);
    let skip_region = a.if_icmpne();
    a.sipush(region as i16);
    a.op(0xac); // ireturn
    a.patch(skip_region);
    if let Some(country) = country {
        a.op(0x1b);
        a.sipush(19);
        let skip_country = a.if_icmpne();
        a.sipush(country as i16);
        a.op(0xac);
        a.patch(skip_country);
    }
    a.invokestatic(get_instance);
    a.op(0x1b);
    a.invokevirtual(get_psr);
    a.op(0xac);
    a
}

fn method(
    access: u16,
    name: u16,
    desc: u16,
    code: &Asm,
    max_stack: u16,
    max_locals: u16,
    code_name: u16,
) -> Vec<u8> {
    let mut attr = Vec::new();
    attr.extend_from_slice(&max_stack.to_be_bytes());
    attr.extend_from_slice(&max_locals.to_be_bytes());
    attr.extend_from_slice(&(code.code.len() as u32).to_be_bytes());
    attr.extend_from_slice(&code.code);
    attr.extend_from_slice(&0u16.to_be_bytes()); // exception table
    attr.extend_from_slice(&0u16.to_be_bytes()); // code attributes

    let mut out = Vec::new();
    out.extend_from_slice(&access.to_be_bytes());
    out.extend_from_slice(&name.to_be_bytes());
    out.extend_from_slice(&desc.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&code_name.to_be_bytes());
    out.extend_from_slice(&(attr.len() as u32).to_be_bytes());
    out.extend_from_slice(&attr);
    out
}

#[derive(Default)]
struct Pool {
    items: Vec<PoolItem>,
}

enum PoolItem {
    Utf8(String),
    Class(u16),
    NameAndType(u16, u16),
    Method(u16, u16),
}

impl Pool {
    fn utf8(&mut self, s: &str) -> u16 {
        self.items.push(PoolItem::Utf8(s.to_string()));
        self.items.len() as u16
    }
    fn class(&mut self, name: u16) -> u16 {
        self.items.push(PoolItem::Class(name));
        self.items.len() as u16
    }
    fn nat(&mut self, name: u16, desc: u16) -> u16 {
        self.items.push(PoolItem::NameAndType(name, desc));
        self.items.len() as u16
    }
    fn method(&mut self, class: u16, nat: u16) -> u16 {
        self.items.push(PoolItem::Method(class, nat));
        self.items.len() as u16
    }
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&((self.items.len() as u16) + 1).to_be_bytes());
        for item in &self.items {
            match item {
                PoolItem::Utf8(s) => {
                    out.push(1);
                    let b = s.as_bytes();
                    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
                    out.extend_from_slice(b);
                }
                PoolItem::Class(n) => {
                    out.push(7);
                    out.extend_from_slice(&n.to_be_bytes());
                }
                PoolItem::NameAndType(n, d) => {
                    out.push(12);
                    out.extend_from_slice(&n.to_be_bytes());
                    out.extend_from_slice(&d.to_be_bytes());
                }
                PoolItem::Method(c, n) => {
                    out.push(10);
                    out.extend_from_slice(&c.to_be_bytes());
                    out.extend_from_slice(&n.to_be_bytes());
                }
            }
        }
    }
}

#[derive(Default)]
struct Asm {
    code: Vec<u8>,
}

impl Asm {
    fn op(&mut self, b: u8) {
        self.code.push(b);
    }
    fn sipush(&mut self, v: i16) {
        self.op(0x11);
        self.code.extend_from_slice(&(v as u16).to_be_bytes());
    }
    fn if_icmpne(&mut self) -> usize {
        self.op(0xa0);
        let at = self.code.len();
        self.code.extend_from_slice(&0u16.to_be_bytes());
        at
    }
    fn patch(&mut self, operand_at: usize) {
        let opcode_at = operand_at - 1;
        let rel = (self.code.len() as i32 - opcode_at as i32) as i16;
        self.code[operand_at..operand_at + 2].copy_from_slice(&(rel as u16).to_be_bytes());
    }
    fn new_(&mut self, class_index: u16) {
        self.op(0xbb);
        self.code.extend_from_slice(&class_index.to_be_bytes());
    }
    fn invokespecial(&mut self, index: u16) {
        self.op(0xb7);
        self.code.extend_from_slice(&index.to_be_bytes());
    }
    fn invokestatic(&mut self, index: u16) {
        self.op(0xb8);
        self.code.extend_from_slice(&index.to_be_bytes());
    }
    fn invokevirtual(&mut self, index: u16) {
        self.op(0xb6);
        self.code.extend_from_slice(&index.to_be_bytes());
    }
}

/// Minimal class whose pool contains `strings`, named `java/lang/Object` so it is not the shim.
#[cfg(test)]
pub(crate) fn class_with_utf8(strings: &[&[u8]]) -> Vec<u8> {
    let mut pool: Vec<Entry> = vec![
        Entry::Utf8(b"java/lang/Object".to_vec()),
        Entry::Raw {
            tag: 7,
            body: 1u16.to_be_bytes().to_vec(),
            slots: 1,
        },
    ];
    for s in strings {
        pool.push(Entry::Utf8(s.to_vec()));
    }
    // access, this=2 (the Class entry), super=2, no interfaces/fields/methods/attrs
    let tail = {
        let mut t = Vec::new();
        t.extend_from_slice(&0x0021u16.to_be_bytes());
        t.extend_from_slice(&2u16.to_be_bytes());
        t.extend_from_slice(&2u16.to_be_bytes());
        t.extend_from_slice(&0u16.to_be_bytes());
        t.extend_from_slice(&0u16.to_be_bytes());
        t.extend_from_slice(&0u16.to_be_bytes());
        t.extend_from_slice(&0u16.to_be_bytes());
        t
    };
    write_back(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 47], &pool, tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_exact_names_and_descriptors() {
        let original = class_with_utf8(&[
            b"org/bluray/system/RegisterAccess",
            b"org.bluray.system.RegisterAccess",
            b"()Lorg/bluray/system/RegisterAccess;",
            b"leave-me",
        ]);
        let rewritten = rewrite_register_access(&original).unwrap();
        assert_eq!(rewritten.replaced, 3);
        assert!(!rewritten.skipped_shim);
        let strings = utf8_strings(&rewritten.bytes).unwrap();
        assert!(strings.iter().any(|s| s == b"com/z/v"));
        assert!(strings.iter().any(|s| s == b"com.z.v"));
        assert!(strings.iter().any(|s| s == b"()Lcom/z/v;"));
        assert!(strings.iter().any(|s| s == b"leave-me"));
        assert!(
            strings
                .iter()
                .all(|s| !s.windows(SLASH_NAME.len()).any(|w| w == SLASH_NAME))
        );
        // Pool still parses and the tail (no methods) survived.
        assert!(utf8_strings(&rewritten.bytes).is_ok());
        assert_eq!(&rewritten.bytes[4..8], &[0, 0, 0, 47]);
    }

    #[test]
    fn shim_is_version_47_and_is_not_rewritten() {
        let shim = shim_class(2, Some(0x5553));
        assert_eq!(&shim[0..4], &[0xca, 0xfe, 0xba, 0xbe]);
        assert_eq!(u16::from_be_bytes(shim[6..8].try_into().unwrap()), 47);
        let strings = utf8_strings(&shim).unwrap();
        assert!(
            strings.iter().any(|s| s == SLASH_NAME),
            "shim must call the real class"
        );
        assert!(strings.iter().any(|s| s == b"com/z/v"));
        assert!(
            shim.windows(3).any(|w| w == [0x11, 0x00, 20]),
            "compares PSR 20"
        );
        assert!(
            shim.windows(3).any(|w| w == [0x11, 0x00, 0x02]),
            "returns region B"
        );
        assert!(
            shim.windows(3).any(|w| w == [0x11, 0x55, 0x53]),
            "returns country US"
        );
        let again = rewrite_register_access(&shim).unwrap();
        assert!(again.skipped_shim);
        assert_eq!(again.replaced, 0);
        assert_eq!(again.bytes, shim);
    }

    #[test]
    fn shim_without_country_does_not_embed_psr19_immediate() {
        let shim = shim_class(1, None);
        assert!(shim.windows(3).any(|w| w == [0x11, 0x00, 20]));
        assert!(shim.windows(3).any(|w| w == [0x11, 0x00, 0x01]));
        assert!(!shim.windows(3).any(|w| w == [0x11, 0x00, 19]));
    }

    #[test]
    fn rejects_a_broken_pool() {
        let mut bytes = class_with_utf8(&[b"ok"]);
        // Flip the first pool tag (Utf8) to an unknown tag.
        let tag_at = 10;
        assert_eq!(bytes[tag_at], 1);
        bytes[tag_at] = 99;
        assert!(matches!(
            rewrite_register_access(&bytes),
            Err(ClassError::BadTag(99))
        ));
    }
}
