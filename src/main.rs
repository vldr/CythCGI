extern crate fastcgi;

use std::{
    alloc::Layout,
    cmp,
    collections::HashMap,
    env::{self, args},
    ffi::{CStr, CString, c_char, c_float, c_int, c_void},
    fmt::Write as _,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{self, Path},
    process::ExitCode,
    str::FromStr,
    ptr::{self, null},
    rc::Rc,
    slice,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    hint::black_box,
};

use flate2::{write::GzEncoder, Compression};
use bcrypt::DEFAULT_COST;
use chrono::{DateTime, Local};
use markdown::{CompileOptions, Options};
use percent_encoding::NON_ALPHANUMERIC;

use fastcgi::Request;
use sqlite::{Connection, ConnectionThreadSafe, State, Statement, Value};
use uuid::Uuid;

struct Import {
    path: String,
    modified: SystemTime
}

struct Script {
    text: Rc<Vec<String>>,
    mappings: Rc<HashMap<String, Vec<(i32, i32)>>>,
    imports: Rc<Vec<Import>>,
    functions: Rc<Functions>,
    vm: *const c_void,
}

#[derive(Default)]
struct Context {
    input: Vec<u8>,
    output: String,
    headers: String,
    connections: Vec<ConnectionThreadSafe>,
    statements: Vec<Statement>,
    environs: Rc<HashMap<String, String>>,
    text: Rc<Vec<String>>,
    mappings: Rc<HashMap<String, Vec<(i32, i32)>>>,
    imports: Rc<Vec<Import>>,
    functions: Rc<Functions>,
}

fn ensure_parent_dir(path: &str) {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
}

#[cfg(unix)]
fn make_world_readable(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
}

#[cfg(not(unix))]
fn make_world_readable(_path: &str) {}

#[repr(C)]
#[derive(Copy, Clone)]
struct Functions {
    map_init: unsafe extern "C" fn(this: *const c_void) -> *const c_void,
    map_set: unsafe extern "C" fn(this: *const c_void, key: *const CyString, value: *const c_void),
}

impl Default for Functions {
    fn default() -> Self {
        unsafe {
            Functions {
                map_init: std::mem::transmute(black_box(0u64)),
                map_set: std::mem::transmute(black_box(0u64)),
            }
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CyString {
    pub length: i32,
    pub data: [u8; 0],
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CyArray<T> {
    pub length: i32,
    pub capacity: i32,
    pub data: *mut T,
}

impl<T> CyArray<T> {
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        unsafe { std::slice::from_raw_parts(self.data, self.length as usize).iter() }
    }
}

#[repr(C)]
pub struct FetchOptions {
    pub method: *mut CyString,
    pub body: *mut CyString,
    pub header_keys: *mut CyArray<*mut CyString>,
    pub header_values: *mut CyArray<*mut CyString>,
}

#[repr(C)]
pub struct FetchResult {
    pub status: c_int,
    pub body: *mut CyString,
}

unsafe extern "C" {
    fn cyth_init() -> *const c_void;
    fn cyth_set_error_callback(vm: *const c_void, error_callback: *const c_void);
    fn cyth_set_panic_callback(vm: *const c_void, panic_callback: *const c_void);
    fn cyth_set_import_callback(vm: *const c_void, panic_callback: *const c_void);
    fn cyth_load_function(vm: *const c_void, signature: *const c_char, func: *const c_void) -> c_int;
    fn cyth_load_string(vm: *const c_void, filename: *const c_char, source: *const c_char) -> c_int;
    fn cyth_get_function_unsafe(vm: *const c_void, name: *const c_char) -> *const c_void;
    fn cyth_compile(vm: *const c_void) -> c_int;
    fn cyth_run(vm: *const c_void);
    fn cyth_destroy(vm: *const c_void);
    fn cyth_alloc(atomic: c_int, size: usize) -> *const c_void;
}

fn cyth_new<T>(atomic: c_int) -> *mut T {
    unsafe {
        let layout =
            Layout::from_size_align(std::mem::size_of::<T>(), std::mem::align_of::<T>()).unwrap();

        let cyth_object = cyth_alloc(atomic, layout.size()) as *mut T;
        if cyth_object.is_null() {
            std::alloc::handle_alloc_error(layout);
        }

        cyth_object
    }
}

fn cyth_new_string(string: &str) -> *mut CyString {
    unsafe {
        let layout = Layout::from_size_align(
            std::mem::size_of::<CyString>() + string.len(),
            std::mem::align_of::<CyString>(),
        )
        .unwrap();

        let cyth_string = cyth_alloc(1, layout.size()) as *mut CyString;
        if cyth_string.is_null() {
            std::alloc::handle_alloc_error(layout);
        }

        (*cyth_string).length = string.len() as i32;
        ptr::copy_nonoverlapping(
            string.as_ptr(),
            (*cyth_string).data.as_mut_ptr(),
            string.len(),
        );

        cyth_string
    }
}

fn cyth_new_array<T: Copy>(list: impl ExactSizeIterator<Item = T>) -> *const CyArray<T> {
    unsafe {
        let data_length = list.len();
        let data_atomic = !std::any::type_name::<T>().starts_with("*") as i32;
        let data_layout = Layout::array::<T>(data_length).unwrap();
        let data_ptr = cyth_alloc(data_atomic, data_layout.size()) as *mut T;
        if data_ptr.is_null() {
            std::alloc::handle_alloc_error(data_layout);
        }

        for (index, item) in list.enumerate() {
            ptr::write(data_ptr.add(index), item);
        }

        let cyth_array_layout = Layout::new::<CyArray<*mut T>>();
        let cyth_array = cyth_alloc(0, cyth_array_layout.size()) as *mut CyArray<T>;
        if cyth_array.is_null() {
            std::alloc::handle_alloc_error(cyth_array_layout);
        }

        (*cyth_array).length = data_length as i32;
        (*cyth_array).capacity = data_length as i32;
        (*cyth_array).data = data_ptr;

        cyth_array
    }
}

fn cyth_tag(tag: usize, bits: usize) -> *const c_void {
    ((tag << 48) | bits) as *const c_void
}

fn cyth_new_json(value: &serde_json::Value) -> *const c_void {
    let context = unsafe { &mut *CONTEXT };

    match value {
        serde_json::Value::Null => null(),
        serde_json::Value::Bool(value) => {
            cyth_tag(1, *value as usize)
        },
        serde_json::Value::Number(value) => {
            cyth_tag(2, (value.as_f64().unwrap() as f32).to_bits() as usize)
        },
        serde_json::Value::String(value) => {
            cyth_tag(3, cyth_new_string(value) as usize)
        },
        serde_json::Value::Array(values) => {
            cyth_tag(4, cyth_new_array(values.iter().map(cyth_new_json)) as usize)
        }
        serde_json::Value::Object(map) => unsafe {
            let this = (context.functions.map_init)(null());

            for (key, value) in map {
                (context.functions.map_set)(this, cyth_new_string(key), cyth_new_json(value));
            }

            cyth_tag(5, this as usize)
        },
    }
}

fn cyth_string_to_str<'a>(cyth_string: *const CyString) -> &'a str {
    unsafe {
        let slice =
            slice::from_raw_parts((*cyth_string).data.as_ptr(), (*cyth_string).length as usize);
        str::from_utf8_unchecked(slice)
    }
}

fn cyth_char_array_to_slice<'a>(cyth_array: *const CyArray<u8>) -> &'a [u8] {
    unsafe { slice::from_raw_parts((*cyth_array).data, (*cyth_array).length as usize) }
}

extern "C" fn error_callback(
    filename: *const c_char,
    start_line: c_int,
    start_column: c_int,
    _end_line: c_int,
    _end_column: c_int,
    message: *const c_char,
) {
    let context = unsafe { &mut *CONTEXT };
    let message = unsafe { CStr::from_ptr(message).to_str().unwrap_or_default() };
    let filename = unsafe { CStr::from_ptr(filename).to_str().unwrap_or_default() };

    let (mapped_line, mapped_column) = if let Some(mapping) = context.mappings.get(filename) {
        mapping
        .get((start_line - 1) as usize)
        .copied()
        .unwrap_or((start_line, 0))
    } else {
        (start_line, 0)
    };

    context.output.push_str(&format!(
        "{}:{}:{}: {}\n",
        filename,
        mapped_line,
        mapped_column + start_column,
        message
    ));
}

extern "C" fn panic_callback(
    filename: *const c_char,
    function: *const c_char,
    line: c_int,
    column: c_int,
) {
    let context = unsafe { &mut *CONTEXT };
    let function = unsafe { CStr::from_ptr(function).to_str().unwrap_or_default() };
    let filename = unsafe { CStr::from_ptr(filename).to_str().unwrap_or_default() };

    if line == 0 && column == 0 {
        context.headers.clear();
        context.headers.push_str("Status: 500 Internal Server Error\r\n");
        context.headers.push_str("Content-Type: text/plain\r\n");

        context.output.push_str(function);
        context.output.push('\n');
    } else {
        let (mapped_line, mapped_column) = if let Some(mapping) = context.mappings.get(filename) {
            mapping
            .get((line - 1) as usize)
            .copied()
            .unwrap_or((line, 0))
        } else {
            (line, 0)
        };

        context.output.push_str(&format!(
            "  at {} ({}:{}:{})\n",
            function,
            filename,
            mapped_line,
            mapped_column + column,
        ));
    }
}

extern "C" fn import_callback(vm: *const c_void, filename: *const c_char, importer_filename: *const c_char) -> c_int {
    let context = unsafe { &mut *CONTEXT };

    let Ok(filename) = (unsafe { CStr::from_ptr(filename).to_str() }) else { return 0; };
    let Ok(importer_filename) = (unsafe { CStr::from_ptr(importer_filename).to_str() }) else { return 0; };
    let Ok(path) = ({
       let filename = Path::new(filename);
       if filename.is_absolute() {
           path::absolute(filename)
       } else {
           let importer = Path::new(importer_filename);
           path::absolute(
            importer
               .parent()
               .unwrap_or_else(|| Path::new(""))
               .join(filename)
            )
       }
    }) else { return 0 };

    let Some(path) = path.to_str() else { return 0; };
    let Some(imports) = Rc::get_mut(&mut context.imports) else { return 0 };
    let Some(mappings) = Rc::get_mut(&mut context.mappings) else { return 0 };
    if mappings.contains_key(path) {
        return 1;
    }

    let mut mapping = Vec::<(i32, i32)>::new();
    let Some(text) = Rc::get_mut(&mut context.text) else { return 0 };
    let Some((source, modified)) = read_script(path, &mut mapping, text) else { return 0; };

    mappings.insert(path.to_string(), mapping);
    imports.push(Import { path: path.to_string(), modified });

    unsafe {
        cyth_load_string(
            vm,
            CString::new(path).unwrap_unchecked().as_ptr(),
            CString::new(source).unwrap_unchecked().as_ptr(),
        )
    }
}

const BUILTINS: &str = r#"
Map<string, string> parseQuery(string query)
    Map<string, string> result = Map<string, string>()

    string[] pairs = query.split("&")
    for string pair in pairs
        string[] parts = pair.split("=")

        if parts.length == 2
            result[parts[0]] = urlDecode(parts[1])

    return result

void sort<T>(T[] array, bool(T, T) comp)
    void swap(T[] array, int i, int j)
        T temp = array[i]
        array[i] = array[j]
        array[j] = temp
    
    int partition(T[] array, bool(T, T) comp, int low, int high)
        T pivot = array[high]
        int i = low - 1

        for int j = low; j < high; j = j + 1
            if comp(array[j], pivot)
                i += 1
                
                swap(array, i, j)

        swap(array, i + 1, high)
        return i + 1

    int low = 0
    int high = array.length - 1
    
    if low >= high
        return
    
    int[] stack 
    stack.push(low)
    stack.push(high)

    while stack.length > 0
        high = stack.pop()
        low = stack.pop()

        int p = partition(array, comp, low, high)

        if p - 1 > low
            stack.push(low)
            stack.push(p - 1)

        if p + 1 < high
            stack.push(p + 1)
            stack.push(high)

class FetchOptions
    string method_
    string body_
    string[] headerKeys
    string[] headerValues

    FetchOptions method(string method)
        method_ = method
        return this

    FetchOptions body(string body)
        body_ = body
        return this

    FetchOptions header(string key, string value)
        headerKeys.push(key)
        headerValues.push(value)
    
        return this

class FetchResult
    int status
    string body

class Database
    int con

    void __init__(string path)
        this.con = sqliteOpen(path)

    Statement prepare(string query)
        int stmt = sqlitePrepare(con, query)
        if stmt
            return Statement(stmt)

        return null

    bool execute(string a)
        return sqliteExecute(con, a)

class Statement
    int stmt

    void __init__(int stmt)
        this.stmt = stmt

    int readInt(string column)
        return sqliteReadInt(stmt, column)

    float readFloat(string column)
        return sqliteReadFloat(stmt, column)

    string readString(string column)
        return sqliteReadString(stmt, column)

    char[] readBytes(string column)
        return sqliteReadBytes(stmt, column)

    bool readNull(string column)
        return sqliteReadNull(stmt, column)

    bool bind(int index, int value)
        return sqliteBind(stmt, index, value)

    bool bind(int index, float value)
        return sqliteBind(stmt, index, value)

    bool bind(int index, string value)
        return sqliteBind(stmt, index, value)
    
    bool bind(int index, char[] value)
        return sqliteBind(stmt, index, value)
    
    bool bind(int index)
        return sqliteBindNull(stmt, index)

    bool next()
        return sqliteNext(stmt)

alias JsonBool = bool
alias JsonNumber = float
alias JsonInteger = int
alias JsonString = string
alias JsonArray = JsonValue[]
alias JsonObject = Map<JsonString, JsonValue>

any JsonValue = JsonBool | JsonNumber | JsonString | JsonArray | JsonObject | JsonInteger

string jsonEncode(JsonValue value)
    void jsonEncodeString(char[] buffer, string value)
        buffer.push('"')

        for char c in value
            if c == '"'
                buffer.push('\\')
                buffer.push('"')
            else if c == '\\'
                buffer.push('\\')
                buffer.push('\\')
            else if c == '\n'
                buffer.push('\\')
                buffer.push('n')
            else if c == '\r'
                buffer.push('\\')
                buffer.push('r')
            else if c == '\t'
                buffer.push('\\')
                buffer.push('t')
            else
                buffer.push(c)
        
        buffer.push('"') 

    void jsonEncode(char[] buffer, JsonValue value)
        if not value
            buffer.pushString("null")

        match value
            case JsonBool
                buffer.pushString(value ? "true" : "false")

            case JsonNumber
                buffer.pushString((string)value)

            case JsonInteger
                buffer.pushString((string)value)

            case JsonString
                jsonEncodeString(buffer, value)

            case JsonArray
                buffer.push('[')

                for JsonValue value in value
                    if it > 0
                        buffer.push(',')
                    
                    jsonEncode(buffer, value)

                buffer.push(']')

            case JsonObject
                buffer.push('{')

                bool first = true
                for int index in value
                    if not first
                        buffer.push(',')

                    jsonEncodeString(buffer, value.keys[index])
                    buffer.push(':')
                    jsonEncode(buffer, value.values[index])

                    first = false

                buffer.push('}')

    char[] buffer
    jsonEncode(buffer, value)

    return buffer.toString()

class Map<K, V>
    K[] keys
    V[] values
    bool[] used
    int bucketCount
    int size

    void __init__()
        bucketCount = 32
        size = 0

        keys.reserve(bucketCount)
        values.reserve(bucketCount)
        used.reserve(bucketCount)
    
    void __set__(K key, V value)
        insertAndResize(key, value)

    V __get__(K key)
        return get(key)

    MapIterator __begin__()
        MapIterator iterator = MapIterator()
        while iterator.index < used.length and not used[iterator.index]
            iterator.index += 1
        return iterator

    bool __hasNext__(MapIterator iterator)
        return iterator.index < used.length

    MapIterator __next__(MapIterator iterator)
        iterator.index += 1
        while iterator.index < used.length and not used[iterator.index]
            iterator.index += 1
        return iterator

    int __get__(MapIterator iterator)
        return iterator.index

    int hash(K key)
        int h = key.hash() % bucketCount
        if h < 0
            h *= -1
        return h

    void insert(K key, V value)
        int index = hash(key)

        while used[index]
            if keys[index] == key
                values[index] = value
                return
            index = (index + 1) % bucketCount

        keys[index] = key
        values[index] = value
        used[index] = true
        size += 1

    void insertAndResize(K key, V value)
        void resize()
            K[] oldKeys = keys
            V[] oldValues = values
            bool[] oldUsed = used
            int oldCount = bucketCount

            bucketCount = bucketCount * 2
            size = 0
            keys = []
            values = []
            used = []
            keys.reserve(bucketCount)
            values.reserve(bucketCount)
            used.reserve(bucketCount)

            for int i = 0; i < oldCount; i += 1
                if oldUsed[i]
                    insert(oldKeys[i], oldValues[i])

        insert(key, value)

        float threshold = 0.75
        if size > bucketCount * threshold
            resize()

    bool contains(K key)
        int index = hash(key)
        int start = index

        while used[index]
            if keys[index] == key
                return true
            index = (index + 1) % bucketCount
            if index == start
                return false

        return false

    V get(K key)
        int index = hash(key)
        int start = index

        while used[index]
            if keys[index] == key
                return values[index]
            index = (index + 1) % bucketCount
            if index == start
                break

        return V()

    void remove(K key)
        int index = hash(key)
        int start = index

        while used[index]
            if keys[index] == key
                used[index] = false
                size -= 1

                int next = (index + 1) % bucketCount
                while used[next]
                    K rehashKey = keys[next]
                    V rehashValue = values[next]
                    used[next] = false
                    size -= 1
                    insert(rehashKey, rehashValue)
                    next = (next + 1) % bucketCount

                return

            index = (index + 1) % bucketCount
            if index == start
                return

class MapIterator
    int index
"#;

static mut CONTEXT: *mut Context = ptr::null_mut();

fn read_script(
    path: &str,
    mapping: &mut Vec<(i32, i32)>,
    text: &mut Vec<String>,
) -> Option<(String, SystemTime)> {
    fn dedent(
        input: &str,
        mapping: &mut Vec<(i32, i32)>,
        mut line: i32,
        mut column: i32,
    ) -> String {
        let lines: Vec<&str> = input.lines().collect();

        let min_indent = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0);

        let mut result = String::new();

        for text in lines {
            if text.trim().is_empty() {
                line += 1;
                column = 1;

                continue;
            }

            let start = cmp::min(min_indent, text.len() - text.trim_start().len());
            result.push_str(&text[start..]);
            result.push('\n');

            mapping.push((line, (column - 1) + start as i32));

            line += 1;
            column = 1;
        }

        result
    }

    let Ok(metadata) = fs::metadata(path) else { return None; };
    let Ok(modified) = metadata.modified() else { return None; };
    let Ok(input) = fs::read_to_string(path) else { return None; };

    let mut output = String::new();
    let mut code = false;
    let mut line = 1;
    let mut column = 1;

    let mut start = 0;
    let mut start_line = 1;
    let mut start_column = 1;

    for i in 0..input.len() {
        if input.as_bytes()[i] == b'\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }

        if code {
            if input.as_bytes()[i] == b'?' && i + 1 < input.len() && input.as_bytes()[i + 1] == b'>'
            {
                output += &dedent(&input[start..i], mapping, start_line, start_column);

                start_column = column + 1;
                start_line = line;
                start = i + 2;
                code = false;
            }
        } else {
            if input.as_bytes()[i] == b'<' && i + 1 < input.len() && input.as_bytes()[i + 1] == b'?'
            {
                if start < i {
                    output += "printInternal(";
                    output += &text.len().to_string();
                    output += ")\n";

                    mapping.push((start_line, start_column - 1));
                    text.push(input[start..i].to_owned());
                }

                start_column = column + 1;
                start_line = line;
                start = i + 2;
                code = true;
            }
        }
    }

    if code {
        output += &dedent(&input[start..], mapping, start_line, start_column);
    } else {
        if start < input.len() {
            output += "printInternal(";
            output += &text.len().to_string();
            output += ")\n";

            mapping.push((start_line, start_column - 1));
            text.push(input[start..].to_owned());
        }
    }

    assert_eq!(output.lines().count(), mapping.len());

    mapping.push((line, column - 1));

    Some((output, modified))
}

fn run_script(req: &mut Request, context: &mut Context, script: &Script) {
    let instant = Instant::now();
    context.text = script.text.clone();
    context.mappings = script.mappings.clone();
    context.functions = script.functions.clone();
    context.environs = req.params();
    context.headers.clear();
    context.output.clear();
    context.input.clear();
    req.stdin().read_to_end(&mut context.input).ok();

    unsafe { cyth_run(script.vm) };

    if !context.headers.contains("Content-Type:") {
        context
            .headers
            .push_str("Content-Type: text/html; charset=UTF-8\r\n");
    }

    let gzipped = context.environs.get("HTTP_ACCEPT_ENCODING")
                                        .map_or(false, |v| v.contains("gzip"));
    if gzipped {
        context.headers.push_str("Content-Encoding: gzip\r\n");
        context.headers.push_str("Vary: Accept-Encoding\r\n");
    }

    let mut stdout = req.stdout();
    write!(
        &mut stdout,
        "{}\
        Interval: {:?}\r\n\
        \r\n",
        context.headers,
        instant.elapsed()
    ).ok();

    if gzipped {
        let mut gzip = GzEncoder::new(&mut stdout, Compression::fast());
        gzip.write_all(context.output.as_bytes()).ok();
        gzip.finish().ok();
    } else {
        stdout.write_all(context.output.as_bytes()).ok();
    }

    context.statements.clear();
    context.connections.clear();
}

fn compile_script(vm: *const c_void) -> c_int {
    unsafe {
        unsafe extern "C" fn print(input: *const CyString) {
            let context = unsafe { &mut *CONTEXT };
            context.output.push_str(cyth_string_to_str(input));
        }
        cyth_load_function(vm, c"void print(string n)".as_ptr(), print as *const c_void);

        unsafe extern "C" fn println(input: *const CyString) {
            let context = unsafe { &mut *CONTEXT };
            context.output.push_str(cyth_string_to_str(input));
            context.output.push('\n');
        }
        cyth_load_function(
            vm,
            c"void println(string n)".as_ptr(),
            println as *const c_void,
        );

        unsafe extern "C" fn print_internal(n: i32) {
            let context = unsafe { &mut *CONTEXT };

            if let Some(text) = context.text.get(n as usize) {
                context.output.write_str(text).unwrap();
            }
        }
        cyth_load_function(
            vm,
            c"void printInternal(int n)".as_ptr(),
            print_internal as *const c_void,
        );

        unsafe extern "C" fn parse_int_radix(input: *const CyString, radix: c_int) -> c_int {
            let input = cyth_string_to_str(input);

            c_int::from_str_radix(input, radix as u32).unwrap_or_default()
        }
        cyth_load_function(
            vm,
            c"int parseInt(string n, int m)".as_ptr(),
            parse_int_radix as *const c_void,
        );

        unsafe extern "C" fn parse_int(input: *const CyString) -> c_int {
            let input = cyth_string_to_str(input);

            c_int::from_str_radix(input, 10).unwrap_or_default()
        }
        cyth_load_function(
            vm,
            c"int parseInt(string n)".as_ptr(),
            parse_int as *const c_void,
        );

        unsafe extern "C" fn parse_float(input: *const CyString) -> c_float {
            let input = cyth_string_to_str(input);

            input.parse::<f32>().unwrap_or_default()
        }
        cyth_load_function(
            vm,
            c"float parseFloat(string n)".as_ptr(),
            parse_float as *const c_void,
        );

        unsafe extern "C" fn url_encode(input: *const CyString) -> *const CyString {
            let input = cyth_string_to_str(input);
            let output = percent_encoding::utf8_percent_encode(input, NON_ALPHANUMERIC).to_string();

            cyth_new_string(&output)
        }
        cyth_load_function(
            vm,
            c"string urlEncode(string n)".as_ptr(),
            url_encode as *const c_void,
        );

        unsafe extern "C" fn url_decode(input: *const CyString) -> *const CyString {
            let input = cyth_string_to_str(input);
            let output = percent_encoding::percent_decode_str(input)
                .decode_utf8()
                .unwrap_or("".into())
                .into_owned()
                .replace("+", " ");

            cyth_new_string(&output)
        }
        cyth_load_function(
            vm,
            c"string urlDecode(string n)".as_ptr(),
            url_decode as *const c_void,
        );

        unsafe extern "C" fn markdown_with_options(input: *const CyString, allow_dangerous_html: bool) -> *const CyString {
            let input = cyth_string_to_str(input);
            let output = markdown::to_html_with_options(
                input,
                &Options {
                    compile: CompileOptions {
                        allow_dangerous_html,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap_or("".to_owned());

            cyth_new_string(&output)
        }
        cyth_load_function(
            vm,
            c"string markdown(string n, bool m)".as_ptr(),
            markdown_with_options as *const c_void,
        );

        unsafe extern "C" fn markdown(input: *const CyString) -> *const CyString {
            unsafe { markdown_with_options(input, false) }
        }
        cyth_load_function(
            vm,
            c"string markdown(string n)".as_ptr(),
            markdown as *const c_void,
        );

        unsafe extern "C" fn hash(input: *const CyString) -> *const CyString {
            let input = cyth_string_to_str(input);
            let output = bcrypt::hash(input, DEFAULT_COST).unwrap_or_default();
            cyth_new_string(&output)
        }
        cyth_load_function(vm, c"string hash(string n)".as_ptr(), hash as *const c_void);

        unsafe extern "C" fn verify(password: *const CyString, hash: *const CyString) -> bool {
            let password = cyth_string_to_str(password);
            let hash = cyth_string_to_str(hash);

            bcrypt::verify(password, hash).unwrap_or_default()
        }
        cyth_load_function(
            vm,
            c"bool verify(string n, string m)".as_ptr(),
            verify as *const c_void,
        );

        unsafe extern "C" fn body() -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let text = String::from_utf8_lossy(&context.input);
            cyth_new_string(&text)
        }
        cyth_load_function(vm, c"string body()".as_ptr(), body as *const c_void);

        unsafe extern "C" fn file_exists(path: *const CyString) -> bool {
            Path::new(cyth_string_to_str(path)).exists()
        }
        cyth_load_function(vm, c"bool fileExists(string path)".as_ptr(), file_exists as *const c_void);

        unsafe extern "C" fn file_size(path: *const CyString) -> c_int {
            match fs::metadata(cyth_string_to_str(path)) {
                Ok(m) => m.len() as c_int,
                Err(_) => -1,
            }
        }
        cyth_load_function(vm, c"int fileSize(string path)".as_ptr(), file_size as *const c_void);

        unsafe extern "C" fn write_file(path: *const CyString, content: *const CyString) -> bool {
            let path = cyth_string_to_str(path);
            let content = cyth_string_to_str(content);
            ensure_parent_dir(path);
            if fs::write(path, content.as_bytes()).is_ok() {
                make_world_readable(path);
                true
            } else {
                false
            }
        }
        cyth_load_function(vm, c"bool writeFile(string path, string content)".as_ptr(), write_file as *const c_void);

        unsafe extern "C" fn delete_file(path: *const CyString) -> bool {
            fs::remove_file(cyth_string_to_str(path)).is_ok()
        }
        cyth_load_function(vm, c"bool deleteFile(string path)".as_ptr(), delete_file as *const c_void);

        unsafe extern "C" fn copy_file(src: *const CyString, dst: *const CyString) -> bool {
            let src = cyth_string_to_str(src);
            let dst = cyth_string_to_str(dst);
            ensure_parent_dir(dst);
            if fs::copy(src, dst).is_ok() {
                make_world_readable(dst);
                true
            } else {
                false
            }
        }
        cyth_load_function(vm, c"bool copyFile(string src, string dst)".as_ptr(), copy_file as *const c_void);

        unsafe extern "C" fn move_file(src: *const CyString, dst: *const CyString) -> bool {
            let src = cyth_string_to_str(src);
            let dst = cyth_string_to_str(dst);
            ensure_parent_dir(dst);
            if fs::rename(src, dst).is_ok() {
                make_world_readable(dst);
                return true;
            }
            if fs::copy(src, dst).is_ok() {
                let _ = fs::remove_file(src);
                make_world_readable(dst);
                return true;
            }
            false
        }
        cyth_load_function(vm, c"bool moveFile(string src, string dst)".as_ptr(), move_file as *const c_void);

        unsafe extern "C" fn create_dir(path: *const CyString) -> bool {
            fs::create_dir_all(cyth_string_to_str(path)).is_ok()
        }
        cyth_load_function(vm, c"bool createDir(string path)".as_ptr(), create_dir as *const c_void);

        unsafe extern "C" fn query() -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let default = String::new();
            let query = context.environs.get("QUERY_STRING").unwrap_or(&default);

            cyth_new_string(query)
        }
        cyth_load_function(vm, c"string query()".as_ptr(), query as *const c_void);

        unsafe extern "C" fn method() -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let default = String::new();
            let query = context.environs.get("REQUEST_METHOD").unwrap_or(&default);

            cyth_new_string(query)
        }
        cyth_load_function(
            vm,
            c"string method()".as_ptr(),
            method as *const c_void,
        );

        unsafe extern "C" fn header(input: *const CyString) {
            let context = unsafe { &mut *CONTEXT };
            let input = cyth_string_to_str(input);

            context.headers.push_str(input);
            context.headers.push_str("\r\n");
        }
        cyth_load_function(
            vm,
            c"void header(string n)".as_ptr(),
            header as *const c_void,
        );

        unsafe extern "C" fn cookie(name: *const CyString) -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let name = cyth_string_to_str(name);
            let empty_string = String::new();
            let cookie = context.environs.get("HTTP_COOKIE").unwrap_or(&empty_string);

            if let Some(mut start) = cookie.find(&(name.to_owned() + "=")) {
                start += name.len() + 1;

                let mut end = start;
                while end < cookie.len() {
                    if cookie.as_bytes()[end] == b';' {
                        break;
                    }

                    end += 1;
                }

                let result = &cookie[start..end].trim().to_owned();
                cyth_new_string(result)
            } else {
                cyth_new_string(&empty_string)
            }
        }
        cyth_load_function(
            vm,
            c"string cookie(string n)".as_ptr(),
            cookie as *const c_void,
        );

        unsafe extern "C" fn uuid() -> *const CyString {
            let uuid = Uuid::new_v4();
            cyth_new_string(&uuid.as_hyphenated().to_string())
        }
        cyth_load_function(vm, c"string uuid()".as_ptr(), uuid as *const c_void);

        unsafe extern "C" fn get_environ(key: *const CyString) -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let key = cyth_string_to_str(key);

            let empty_string = String::new();
            let environ = context.environs.get(key).unwrap_or(&empty_string);

            cyth_new_string(environ)
        }
        cyth_load_function(
            vm,
            c"string getEnviron(string n)".as_ptr(),
            get_environ as *const c_void,
        );

        unsafe extern "C" fn get_environs() -> *const CyArray<*mut CyString> {
            let context = unsafe { &mut *CONTEXT };

            cyth_new_array(
                context
                    .environs
                    .keys()
                    .map(|key| cyth_new_string(key.as_str())),
            )
        }
        cyth_load_function(
            vm,
            c"string[] getEnvirons()".as_ptr(),
            get_environs as *const c_void,
        );

        unsafe extern "C" fn date(epoch: c_int, format: *const CyString) -> *const CyString {
            let format = cyth_string_to_str(format);
            let datetime = DateTime::<Local>::from(UNIX_EPOCH + Duration::from_secs(epoch as u64));
            let result = datetime.format(format).to_string();

            cyth_new_string(&result)
        }
        cyth_load_function(
            vm,
            c"string date(int n, string m)".as_ptr(),
            date as *const c_void,
        );

        unsafe extern "C" fn now() -> c_int {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i32
        }
        cyth_load_function(vm, c"int now()".as_ptr(), now as *const c_void);

        unsafe extern "C" fn fetch_with_options(
            path: *const CyString,
            options: *const FetchOptions,
        ) -> *const FetchResult {
            let path = cyth_string_to_str(path);

            let (body, request) = if options.is_null() {
                ("", ureq::request("GET", path))
            } else {
                let method = cyth_string_to_str(unsafe { (*options).method });
                let body = cyth_string_to_str(unsafe { (*options).body });
                let header_keys = unsafe { *(*options).header_keys };
                let header_values = unsafe { *(*options).header_values };

                let mut request = ureq::request(method, path);
                for (key, value) in header_keys.iter().zip(header_values.iter()) {
                    request = request.set(cyth_string_to_str(*key), cyth_string_to_str(*value));
                }

                (body, request)
            };

            let response = match request.send_string(body) {
                Ok(response) => response,
                Err(err) => {
                    if let Some(response) = err.into_response() {
                        response
                    } else {
                        return null();
                    }
                }
            };

            let result = cyth_new::<FetchResult>(0);
            unsafe { (*result).status = response.status() as c_int };
            unsafe {
                (*result).body = cyth_new_string(&response.into_string().unwrap_or_default())
            };
            result
        }
        cyth_load_function(
            vm,
            c"FetchResult fetch(string n, FetchOptions options)".as_ptr(),
            fetch_with_options as *const c_void,
        );

        unsafe extern "C" fn fetch(path: *const CyString) -> *const FetchResult {
            unsafe { fetch_with_options(path, null()) }
        }
        cyth_load_function(
            vm,
            c"FetchResult fetch(string n)".as_ptr(),
            fetch as *const c_void,
        );

        unsafe extern "C" fn json_decode(json: *const CyString) -> *const c_void {
            let json = cyth_string_to_str(json);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(json) {
                return cyth_new_json(&value);
            }

            null()
        }
        cyth_load_function(
            vm,
            c"JsonValue jsonDecode(string n)".as_ptr(),
            json_decode as *const c_void,
        );

        unsafe extern "C" fn sqlite_open(path: *const CyString) -> c_int {
            let context = unsafe { &mut *CONTEXT };
            let path = cyth_string_to_str(path);
            let connection = Connection::open_thread_safe(path);

            match connection {
                Ok(connection) => {
                    context.connections.push(connection);
                    context.connections.len() as c_int
                }
                Err(_) => {
                    0
                }
            }
        }
        cyth_load_function(
            vm,
            c"int sqliteOpen(string n)".as_ptr(),
            sqlite_open as *const c_void,
        );

        unsafe extern "C" fn sqlite_execute(id: c_int, query: *const CyString) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let query = cyth_string_to_str(query);
            let Some(connection) = context.connections.get_mut((id - 1) as usize) else {
                return false;
            };

            connection.execute(query).is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteExecute(int n, string m)".as_ptr(),
            sqlite_execute as *const c_void,
        );

        unsafe extern "C" fn sqlite_prepare(id: c_int, query: *const CyString) -> c_int {
            let context = unsafe { &mut *CONTEXT };

            let query = cyth_string_to_str(query);
            let Some(connection) = context.connections.get_mut((id - 1) as usize) else {
                return 0;
            };

            match connection.prepare(query) {
                Ok(statement) => {
                    context.statements.push(statement);
                    context.statements.len() as c_int
                }
                Err(_) => {
                    0
                }
            }
        }
        cyth_load_function(
            vm,
            c"int sqlitePrepare(int n, string m)".as_ptr(),
            sqlite_prepare as *const c_void,
        );

        unsafe extern "C" fn sqlite_bind_int(id: c_int, index: c_int, value: c_int) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            statement.bind((index as usize, value as i64)).is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteBind(int n, int m, int q)".as_ptr(),
            sqlite_bind_int as *const c_void,
        );

        unsafe extern "C" fn sqlite_bind_float(id: c_int, index: c_int, value: c_float) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            statement.bind((index as usize, value as f64)).is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteBind(int n, int m, float q)".as_ptr(),
            sqlite_bind_float as *const c_void,
        );

        unsafe extern "C" fn sqlite_bind_char(
            id: c_int,
            index: c_int,
            value: *const CyArray<u8>,
        ) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            let slice = cyth_char_array_to_slice(value);
            statement.bind((index as usize, slice)).is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteBind(int n, int m, char[] q)".as_ptr(),
            sqlite_bind_char as *const c_void,
        );

        unsafe extern "C" fn sqlite_bind_string(
            id: c_int,
            index: c_int,
            value: *const CyString,
        ) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            statement.bind((index as usize, value)).is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteBind(int n, int m, string q)".as_ptr(),
            sqlite_bind_string as *const c_void,
        );

        unsafe extern "C" fn sqlite_bind_null(id: c_int, index: c_int) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            statement
                .bind((index as usize, sqlite::Value::Null))
                .is_ok()
        }
        cyth_load_function(
            vm,
            c"bool sqliteBindNull(int n, int m)".as_ptr(),
            sqlite_bind_null as *const c_void,
        );

        unsafe extern "C" fn sqlite_next(id: c_int) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            let state = statement.next();

            match state {
                Ok(state) => state == State::Row,
                Err(_) => false,
            }
        }
        cyth_load_function(
            vm,
            c"bool sqliteNext(int n)".as_ptr(),
            sqlite_next as *const c_void,
        );

        unsafe extern "C" fn sqlite_read_int(id: c_int, value: *const CyString) -> c_int {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return 0;
            };

            statement.read::<i64, &str>(value).unwrap_or_default() as c_int
        }
        cyth_load_function(
            vm,
            c"int sqliteReadInt(int n, string m)".as_ptr(),
            sqlite_read_int as *const c_void,
        );

        unsafe extern "C" fn sqlite_read_float(id: c_int, value: *const CyString) -> c_float {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return 0.0;
            };

            statement.read::<f64, &str>(value).unwrap_or_default() as c_float
        }
        cyth_load_function(
            vm,
            c"float sqliteReadFloat(int n, string m)".as_ptr(),
            sqlite_read_float as *const c_void,
        );

        unsafe extern "C" fn sqlite_read_char(
            id: c_int,
            value: *const CyString,
        ) -> *const CyArray<u8> {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);

            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return cyth_new_array([].iter().copied());
            };

            let bytes = statement.read::<Vec<u8>, &str>(value).unwrap_or_default();
            cyth_new_array(bytes.iter().copied())
        }
        cyth_load_function(
            vm,
            c"char[] sqliteReadBytes(int n, string m)".as_ptr(),
            sqlite_read_char as *const c_void,
        );

        unsafe extern "C" fn sqlite_read_string(
            id: c_int,
            value: *const CyString,
        ) -> *const CyString {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return cyth_new_string("");
            };

            cyth_new_string(&statement.read::<String, &str>(value).unwrap_or_default())
        }
        cyth_load_function(
            vm,
            c"string sqliteReadString(int n, string m)".as_ptr(),
            sqlite_read_string as *const c_void,
        );

        unsafe extern "C" fn sqlite_read_null(id: c_int, value: *const CyString) -> bool {
            let context = unsafe { &mut *CONTEXT };
            let value = cyth_string_to_str(value);
            let Some(statement) = context.statements.get_mut((id - 1) as usize) else {
                return false;
            };

            let result: Value = statement.read(value).unwrap_or_default();
            result == Value::Null
        }
        cyth_load_function(
            vm,
            c"bool sqliteReadNull(int n, string m)".as_ptr(),
            sqlite_read_null as *const c_void,
        );

        cyth_compile(vm)
    }
}

fn request(mut req: Request, context: &mut Context, scripts: &mut HashMap<String, Script>) {
    let Some(path) = req.param("SCRIPT_FILENAME") else {
        write!(
            &mut req.stdout(),
            "Status: 500 Internal Server Error\r\n\
            Content-Type: text/plain\r\n\
            \r\n\
            {}",
            "Missing 'SCRIPT_FILENAME' environment variable"
        )
        .unwrap_or(());
        return;
    };

    let script = scripts.get_mut(&path);
    if script.is_none() || unsafe {
        script
        .as_ref()
        .unwrap_unchecked()
        .imports
        .iter()
        .any(|item| {
            let Ok(metadata) = fs::metadata(&item.path) else { return true; };
            let Ok(modified) = metadata.modified() else { return true; };
            modified.ne(&item.modified)
        })
    }
    {
        unsafe {
            let mut mapping = Vec::<(i32, i32)>::new();
            let mut text = Vec::<String>::new();
            let Some((source, modified)) = read_script(&path, &mut mapping, &mut text) else {
                write!(
                    &mut req.stdout(),
                    "Status: 404 Not Found\r\n\
                    Content-Type: text/plain\r\n\
                    \r\n"
                )
                .unwrap_or(());
                return;
            };

            let mut mappings = HashMap::<String, Vec::<(i32, i32)>>::new();
            mappings.insert(path.clone(), mapping);

            let mut imports = Vec::<Import>::new();
            imports.push(Import { path: path.clone(), modified });

            context.text = text.into();
            context.mappings = mappings.into();
            context.imports = imports.into();
            context.output.clear();

            let builtins = CString::new(BUILTINS).unwrap();
            let builtins_filename = c"<builtin>";
            let source = CString::new(source).unwrap();
            let source_filename = CString::new(path.clone()).unwrap();

            let vm = cyth_init();
            cyth_set_error_callback(vm, error_callback as *const c_void);
            cyth_set_panic_callback(vm, panic_callback as *const c_void);
            cyth_set_import_callback(vm, import_callback as *const c_void);
            cyth_load_string(vm, builtins_filename.as_ptr(), builtins.as_ptr());

            let load_result = cyth_load_string(vm, source_filename.as_ptr(), source.as_ptr());
            let compilation_result = compile_script(vm);

            if load_result == 0 || compilation_result == 0 {
                cyth_destroy(vm);

                write!(
                    &mut req.stdout(),
                    "Status: 500 Internal Server Error\r\n\
                    Content-Type: text/plain\r\n\
                    \r\n\
                    {}",
                    context.output
                )
                .unwrap_or(());
                return;
            }

            if let Some(script) = script {
                cyth_destroy(script.vm);
            }

            let script = Script {
                vm,
                text: context.text.clone(),
                mappings: context.mappings.clone(),
                imports: context.imports.clone(),
                functions: Functions {
                    map_init: std::mem::transmute(cyth_get_function_unsafe(vm, c"Map<string, JsonValue>()".as_ptr())),
                    map_set: std::mem::transmute(cyth_get_function_unsafe(vm, c"Map<string, JsonValue>.__set__.void(string, JsonValue)".as_ptr())),
                }.into(),
            };

            run_script(&mut req, context, &script);
            scripts.insert(path.clone(), script);
        }
    } else {
        unsafe {
            let context = &mut *CONTEXT;
            let script = script.unwrap_unchecked();
            run_script(&mut req, context, script);
        }
    }
}

fn info() {
    eprintln!("usage: cyth-cgi [listen address]");
    eprintln!();

    #[cfg(unix)]
    eprintln!("When an argument is provided, cyth-cgi will bind and listen on the");
    #[cfg(unix)]
    eprintln!("given TCP address (if it's in the IP:PORT format) or will create");
    #[cfg(unix)]
    eprintln!("and listen on a UNIX socket at the given path.");

    #[cfg(windows)]
    eprintln!("When no arguments are provided, cyth-cgi expects the standard input");
    #[cfg(windows)]
    eprintln!("handle to be a bound WinSock TCP socket. The IIS FastCGI module");
    #[cfg(windows)]
    eprintln!("will do this for you automatically when its protocol is set to TCP.");

    
    #[cfg(windows)]
    eprintln!();
    #[cfg(windows)]
    eprintln!("When an argument is provided, cyth-cgi will bind and listen on the");
    #[cfg(windows)]
    eprintln!("given TCP address.");
}

fn main() -> ExitCode {
    let context = Box::leak(Box::new(Context::default()));
    let mut scripts = HashMap::<String, Script>::new();

    unsafe {
        CONTEXT = context as *mut Context;
    };

    if env::args().count() > 1 {
        let input = args().nth(1).unwrap();

        if let Ok(socket) = SocketAddr::from_str(&input) {
            let listener = TcpListener::bind(socket).unwrap();
            fastcgi::run_tcp(move |req| request(req, context, &mut scripts), &listener);
        } else {
            #[cfg(unix)]
            fastcgi::run(move |req| request(req, context, &mut scripts), &input);

            #[cfg(windows)]
            {
                eprintln!("{} is not a valid IP socket format!", input);
                return ExitCode::FAILURE;
            }
        }
    } else {
        #[cfg(unix)]
        {
            info();
            return ExitCode::FAILURE;
        }

        #[cfg(windows)]
        {
            use std::os::windows::io::{FromRawSocket, RawSocket};
            use windows::Win32::Networking::WinSock::{
                SOCKET, SOCKET_ERROR, WSADATA, WSAEnumNetworkEvents, WSANETWORKEVENTS, WSAStartup,
            };
            use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};

            unsafe {
                let mut data = WSADATA::default();
                let result = WSAStartup(0x0202, &mut data);
                if result != 0 {
                    eprintln!("WSAStartup failed: {}", result);
                    return ExitCode::FAILURE;
                }

                let Ok(handle) = GetStdHandle(STD_INPUT_HANDLE) else {
                    eprintln!("Could not get a standard input handle.");
                    return ExitCode::FAILURE;
                };

                let mut events: WSANETWORKEVENTS = std::mem::zeroed();
                if WSAEnumNetworkEvents(SOCKET(handle.0 as usize), None, &mut events)
                    == SOCKET_ERROR
                {
                    info();
                    return ExitCode::FAILURE;
                }

                let socket = handle.0 as RawSocket;
                let listener = TcpListener::from_raw_socket(socket);

                fastcgi::run_tcp(move |req| request(req, context, &mut scripts), &listener);
            }
        }
    }

    ExitCode::SUCCESS
}
