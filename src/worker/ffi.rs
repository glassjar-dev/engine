//! The loader's half of libffi for WASI (toolchains/python: `libffi-wasi/ffi.c`).
//!
//! WebAssembly cannot call with a signature chosen at run time, so for each signature
//! libffi asks for, this writes a module of one function. The loader instantiates it
//! against the program's memory and function table.
//!
//! A signature is text: one letter per parameter, a colon, then the result's letter if
//! there is one. `i` is i32, `I` i64, `f` f32, `d` f64. Values sit in 8-byte slots.

const I32: u8 = 0x7f;
/// Type 1, table 0.
const CALL_INDIRECT: [u8; 3] = [0x11, 1, 0];

/// A value type's code, and the codes of its load and store instructions.
fn codes(letter: u8) -> Option<(u8, u8, u8)> {
    Some(match letter {
        b'i' => (0x7f, 0x28, 0x36),
        b'I' => (0x7e, 0x29, 0x37),
        b'f' => (0x7d, 0x2a, 0x38),
        b'd' => (0x7c, 0x2b, 0x39),
        _ => return None,
    })
}

fn leb(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        out.push(if value == 0 { byte } else { byte | 0x80 });
        if value == 0 {
            return;
        }
    }
}

/// `i32.const` of a non-negative number.
fn constant(value: u32, out: &mut Vec<u8>) {
    out.push(0x41);
    // Signed LEB128: a set bit 6 in the last byte would read as a sign.
    let mut value = value as i64;
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = value == 0 && byte & 0x40 == 0;
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            return;
        }
    }
}

fn vector(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    leb(items.len() as u32, &mut out);
    out.extend(items.concat());
    out
}

fn name(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    leb(text.len() as u32, &mut out);
    out.extend(text.bytes());
    out
}

fn function_type(params: &[u8], results: &[u8]) -> Vec<u8> {
    let list = |types: &[u8]| vector(&types.iter().map(|&code| vec![code]).collect::<Vec<_>>());
    [vec![0x60], list(params), list(results)].concat()
}

fn import(field: &str, description: &[u8]) -> Vec<u8> {
    [name("env"), name(field), description.to_vec()].concat()
}

fn memory(instruction: u8, offset: u32, out: &mut Vec<u8>) {
    out.extend([instruction, 0]);
    leb(offset, out);
}

fn local_get(index: u32, out: &mut Vec<u8>) {
    out.push(0x20);
    leb(index, out);
}

struct Signature {
    params: Vec<(u8, u8, u8)>,
    result: Option<(u8, u8, u8)>,
}

impl Signature {
    fn parse(text: &str) -> Option<Self> {
        let (params, result) = text.split_once(':')?;
        Some(Self {
            params: params.bytes().map(codes).collect::<Option<_>>()?,
            result: match result.as_bytes() {
                [] => None,
                [letter] => Some(codes(*letter)?),
                _ => return None,
            },
        })
    }

    fn function_type(&self) -> Vec<u8> {
        let params: Vec<u8> = self.params.iter().map(|codes| codes.0).collect();
        let results: Vec<u8> = self.result.iter().map(|codes| codes.0).collect();
        function_type(&params, &results)
    }
}

/// A module exporting one function, `f`, of type 0. It imports the program's memory and
/// function table from `env`, then `imports`.
fn module(types: [Vec<u8>; 2], imports: &[Vec<u8>], locals: &[Vec<u8>], code: Vec<u8>) -> Vec<u8> {
    let shared = [
        import("memory", &[0x02, 0x00, 0x00]),
        import("__indirect_function_table", &[0x01, 0x70, 0x00, 0x00]),
    ];
    let body = [vector(locals), code, vec![0x0b]].concat();
    let mut sized_body = Vec::new();
    leb(body.len() as u32, &mut sized_body);
    sized_body.extend(body);

    let mut out = b"\0asm\x01\0\0\0".to_vec();
    for (id, section) in [
        (1, vector(&types)),
        (2, vector(&[&shared, imports].concat())),
        (3, vector(&[vec![0]])),
        (7, vector(&[[name("f"), vec![0x00, 0x00]].concat()])),
        (10, vector(&[sized_body])),
    ] {
        out.push(id);
        leb(section.len() as u32, &mut out);
        out.extend(section);
    }
    out
}

/// `f(fn, values, result)`: loads the values, calls `fn`, stores what it returns.
pub fn caller(signature: &str) -> Option<Vec<u8>> {
    let signature = Signature::parse(signature)?;
    let mut code = Vec::new();
    if signature.result.is_some() {
        local_get(2, &mut code);
    }
    for (index, &(_, load, _)) in signature.params.iter().enumerate() {
        local_get(1, &mut code);
        memory(load, 8 * index as u32, &mut code);
    }
    local_get(0, &mut code);
    code.extend(CALL_INDIRECT);
    if let Some((_, _, store)) = signature.result {
        memory(store, 0, &mut code);
    }
    Some(module([function_type(&[I32; 3], &[]), signature.function_type()], &[], &[], code))
}

/// `f(...)` of the signature: stores its arguments on the stack and calls
/// `enter(values, result, data)`. `enter` and `data` are imported constants.
pub fn closure(signature: &str) -> Option<Vec<u8>> {
    const STACK_POINTER: u8 = 0;
    const ENTER: u8 = 1;
    const DATA: u8 = 2;
    let signature = Signature::parse(signature)?;
    let count = signature.params.len() as u32;
    let frame = (8 * (count + 1) + 15) & !15;
    let base = count;

    let mut code = vec![0x23, STACK_POINTER];
    constant(frame, &mut code);
    code.push(0x6b);
    code.push(0x22);
    leb(base, &mut code);
    code.extend([0x24, STACK_POINTER]);
    for (index, &(_, _, store)) in signature.params.iter().enumerate() {
        local_get(base, &mut code);
        local_get(index as u32, &mut code);
        memory(store, 8 * index as u32, &mut code);
    }
    local_get(base, &mut code);
    local_get(base, &mut code);
    constant(8 * count, &mut code);
    code.push(0x6a);
    code.extend([0x23, DATA, 0x23, ENTER]);
    code.extend(CALL_INDIRECT);
    local_get(base, &mut code);
    constant(frame, &mut code);
    code.extend([0x6a, 0x24, STACK_POINTER]);
    if let Some((_, load, _)) = signature.result {
        local_get(base, &mut code);
        memory(load, 8 * count, &mut code);
    }

    let global = |field, mutable| import(field, &[0x03, I32, mutable]);
    Some(module(
        [signature.function_type(), function_type(&[I32; 3], &[])],
        &[global("__stack_pointer", 1), global("enter", 0), global("data", 0)],
        &[vec![1, I32]],
        code,
    ))
}
