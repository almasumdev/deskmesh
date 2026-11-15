//! PASS/FAIL output shared by the self-tests. The last line is always
//! `RESULT: <passed> passed, <failed> failed`, and any failure makes the
//! command exit with an error.

use std::error::Error;

#[derive(Default)]
pub struct Report {
    passed: u32,
    failed: u32,
}

impl Report {
    pub fn check(&mut self, name: &str, ok: bool, detail: impl AsRef<str>) -> bool {
        println!(
            "{} {name}: {}",
            if ok { "PASS" } else { "FAIL" },
            detail.as_ref()
        );
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
        }
        ok
    }

    pub fn info(&self, name: &str, detail: impl AsRef<str>) {
        println!("INFO {name}: {}", detail.as_ref());
    }

    pub fn finish(self) -> Result<(), Box<dyn Error>> {
        println!("RESULT: {} passed, {} failed", self.passed, self.failed);
        if self.failed == 0 {
            Ok(())
        } else {
            Err(format!("{} check(s) failed", self.failed).into())
        }
    }
}
