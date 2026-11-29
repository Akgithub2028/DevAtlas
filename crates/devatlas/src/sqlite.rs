use std::os::unix::ffi::OsStrExt;
use std::{
    ffi::{c_char, c_int, c_void, CString},
    path::Path,
    ptr,
};

#[link(name = "libsqlite3.so.0", kind = "dylib", modifiers = "+verbatim")]
extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: *const c_void,
        arg: *mut c_void,
        message: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        stmt: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
    fn sqlite3_reset(stmt: *mut c_void) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut c_void) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut c_void, i: c_int, value: i64) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut c_void,
        i: c_int,
        value: *const c_void,
        len: c_int,
        drop: isize,
    ) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        i: c_int,
        value: *const c_char,
        len: c_int,
        drop: isize,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_int64(stmt: *mut c_void, i: c_int) -> i64;
    fn sqlite3_column_blob(stmt: *mut c_void, i: c_int) -> *const u8;
    fn sqlite3_column_text(stmt: *mut c_void, i: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut c_void, i: c_int) -> c_int;
    fn sqlite3_progress_handler(
        db: *mut c_void,
        steps: c_int,
        callback: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
        context: *mut c_void,
    );
    fn sqlite3_last_insert_rowid(db: *mut c_void) -> i64;
}

#[derive(Debug)]
pub struct Error(pub i32);
pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SQLite error {}", self.0)
    }
}
impl std::error::Error for Error {}
impl From<Error> for std::io::Error {
    fn from(error: Error) -> Self {
        Self::other(error)
    }
}

pub enum Value<'a> {
    Int(i64),
    Blob(&'a [u8]),
    Text(&'a str),
}

fn ok(code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error(code))
    }
}

pub struct Db(*mut c_void);

impl Db {
    pub fn open(path: &Path, write: bool) -> Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error(21))?;
        let mut handle = ptr::null_mut();
        let access = if write { 2 | 4 } else { 1 };
        let rc = unsafe {
            sqlite3_open_v2(path.as_ptr(), &mut handle, access | 0x01000000, ptr::null())
        };
        let db = Self(handle);
        ok(rc)?;
        ok(unsafe { sqlite3_busy_timeout(handle, 2500) })?;
        db.exec("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-4096; PRAGMA trusted_schema=OFF;")?;
        Ok(db)
    }

    pub fn exec(&self, sql: &str) -> Result<()> {
        let sql = CString::new(sql).map_err(|_| Error(21))?;
        ok(unsafe {
            sqlite3_exec(
                self.0,
                sql.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }

    pub fn prepare(&self, sql: &str) -> Result<Stmt<'_>> {
        let sql = CString::new(sql).map_err(|_| Error(21))?;
        let mut stmt = ptr::null_mut();
        ok(unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) })?;
        if stmt.is_null() {
            return Err(Error(21));
        }
        Ok(Stmt { stmt, _db: self })
    }

    pub fn run(&self, sql: &str, params: &[Value<'_>]) -> Result<()> {
        self.prepare(sql)?.run(params)
    }

    pub fn scalar(&self, sql: &str, params: &[Value<'_>]) -> Result<i64> {
        let mut stmt = self.prepare(sql)?;
        stmt.bind(params)?;
        Ok(if stmt.next()? { stmt.int(0) } else { 0 })
    }

    pub fn last_id(&self) -> i64 {
        unsafe { sqlite3_last_insert_rowid(self.0) }
    }

    pub fn cancel_during<F: Fn() -> bool, T>(&self, cancelled: &F, work: impl FnOnce() -> T) -> T {
        unsafe extern "C" fn callback<F: Fn() -> bool>(context: *mut c_void) -> c_int {
            i32::from((&*context.cast::<F>())())
        }
        struct Reset(*mut c_void);
        impl Drop for Reset {
            fn drop(&mut self) {
                unsafe { sqlite3_progress_handler(self.0, 0, None, ptr::null_mut()) };
            }
        }
        let _reset = Reset(self.0);
        unsafe {
            sqlite3_progress_handler(
                self.0,
                2000,
                Some(callback::<F>),
                (cancelled as *const F).cast_mut().cast(),
            )
        };
        work()
    }

    pub fn transaction<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.exec("BEGIN IMMEDIATE")?;
        match work().and_then(|value| self.exec("COMMIT").map(|()| value)) {
            Ok(value) => Ok(value),
            Err(err) => {
                let _ = self.exec("ROLLBACK");
                Err(err)
            }
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

pub struct Stmt<'a> {
    stmt: *mut c_void,
    _db: &'a Db,
}

impl Stmt<'_> {
    pub fn bind(&mut self, params: &[Value<'_>]) -> Result<()> {
        unsafe {
            sqlite3_reset(self.stmt);
            ok(sqlite3_clear_bindings(self.stmt))?;
            for (idx, value) in params.iter().enumerate() {
                let i = idx as c_int + 1;
                // SQLITE_TRANSIENT copies the data, so parameters need only live through bind.
                let rc = match value {
                    Value::Int(n) => sqlite3_bind_int64(self.stmt, i, *n),
                    Value::Blob(b) => {
                        sqlite3_bind_blob(self.stmt, i, b.as_ptr().cast(), b.len() as c_int, -1)
                    }
                    Value::Text(s) => {
                        sqlite3_bind_text(self.stmt, i, s.as_ptr().cast(), s.len() as c_int, -1)
                    }
                };
                ok(rc)?;
            }
        }
        Ok(())
    }

    pub fn run(&mut self, params: &[Value<'_>]) -> Result<()> {
        self.bind(params)?;
        if self.next()? {
            return Err(Error(21));
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<bool> {
        match unsafe { sqlite3_step(self.stmt) } {
            100 => Ok(true),
            101 => Ok(false),
            code => Err(Error(code)),
        }
    }

    pub fn int(&self, i: i32) -> i64 {
        unsafe { sqlite3_column_int64(self.stmt, i) }
    }

    pub fn blob(&self, i: i32) -> &[u8] {
        unsafe {
            let data = sqlite3_column_blob(self.stmt, i);
            let len = sqlite3_column_bytes(self.stmt, i);
            if len == 0 || data.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(data, len as usize)
            }
        }
    }

    pub fn text(&self, i: i32) -> String {
        unsafe {
            let data = sqlite3_column_text(self.stmt, i);
            let len = sqlite3_column_bytes(self.stmt, i);
            if len == 0 || data.is_null() {
                String::new()
            } else {
                String::from_utf8_lossy(std::slice::from_raw_parts(data, len as usize)).into_owned()
            }
        }
    }
}

impl Drop for Stmt<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.stmt) };
    }
}
