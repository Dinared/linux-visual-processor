//! Evaluator for the size expressions in `//!WIDTH` / `//!HEIGHT` directives.

use anyhow::{Result, anyhow, bail};

pub struct Vars {
    pub input: (u32, u32),
    /// Unknown while the output size itself is being evaluated.
    pub output: Option<(u32, u32)>,
}

impl Vars {
    fn get(&self, name: &str) -> Result<f64> {
        let output = || {
            self.output
                .ok_or_else(|| anyhow!("{name} cannot be used to define the output size"))
        };
        Ok(match name {
            "INPUT_WIDTH" => self.input.0 as f64,
            "INPUT_HEIGHT" => self.input.1 as f64,
            "OUTPUT_WIDTH" => output()?.0 as f64,
            "OUTPUT_HEIGHT" => output()?.1 as f64,
            _ => bail!("unknown constant {name}"),
        })
    }
}

/// Evaluates `expr` and rounds it to a texture dimension.
pub fn eval_size(expr: &str, vars: &Vars) -> Result<u32> {
    let value = eval(expr, vars)?;
    if !value.is_finite() || value.round() < 1.0 || value > 32768.0 {
        bail!("expression `{expr}` gives an invalid size ({value})");
    }
    Ok(value.round() as u32)
}

fn eval(expr: &str, vars: &Vars) -> Result<f64> {
    let mut p = Parser { s: expr.as_bytes(), i: 0, vars };
    let value = p.sum()?;
    if p.peek().is_some() {
        bail!("unexpected text at column {} of `{expr}`", p.i + 1);
    }
    Ok(value)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    vars: &'a Vars,
}

impl Parser<'_> {
    fn peek(&mut self) -> Option<u8> {
        while self.s.get(self.i).is_some_and(|c| c.is_ascii_whitespace()) {
            self.i += 1;
        }
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.i += hit as usize;
        hit
    }

    fn sum(&mut self) -> Result<f64> {
        let mut v = self.product()?;
        loop {
            if self.eat(b'+') {
                v += self.product()?;
            } else if self.eat(b'-') {
                v -= self.product()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn product(&mut self) -> Result<f64> {
        let mut v = self.atom()?;
        loop {
            if self.eat(b'*') {
                v *= self.atom()?;
            } else if self.eat(b'/') {
                v /= self.atom()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn take_while(&mut self, f: impl Fn(u8) -> bool) -> &str {
        let start = self.i;
        while self.s.get(self.i).is_some_and(|c| f(*c)) {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i]).unwrap_or("")
    }

    fn atom(&mut self) -> Result<f64> {
        if self.eat(b'-') {
            return Ok(-self.atom()?);
        }
        if self.eat(b'(') {
            let v = self.sum()?;
            if !self.eat(b')') {
                bail!("missing `)`");
            }
            return Ok(v);
        }
        match self.peek() {
            Some(c) if c.is_ascii_digit() || c == b'.' => {
                Ok(self.take_while(|c| c.is_ascii_digit() || c == b'.').parse()?)
            }
            Some(c) if c.is_ascii_alphabetic() => {
                let name = self
                    .take_while(|c| c.is_ascii_alphanumeric() || c == b'_')
                    .to_owned();
                if !self.eat(b'(') {
                    return self.vars.get(&name);
                }
                let mut args = vec![self.sum()?];
                while self.eat(b',') {
                    args.push(self.sum()?);
                }
                if !self.eat(b')') {
                    bail!("missing `)`");
                }
                Ok(match (name.as_str(), args.as_slice()) {
                    ("min", [a, b]) => a.min(*b),
                    ("max", [a, b]) => a.max(*b),
                    ("floor", [a]) => a.floor(),
                    ("ceil", [a]) => a.ceil(),
                    ("round" | "rint", [a]) => a.round(),
                    _ => bail!("unknown function {name}"),
                })
            }
            _ => bail!("incomplete expression"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_with_precedence() {
        let vars = Vars { input: (640, 480), output: None };
        assert_eq!(eval_size("INPUT_WIDTH * 2 + 100", &vars).unwrap(), 1380);
        assert_eq!(eval_size("(INPUT_HEIGHT + 1) / 2", &vars).unwrap(), 241);
        assert_eq!(eval_size("max(INPUT_WIDTH, 1000)", &vars).unwrap(), 1000);
        assert!(eval_size("OUTPUT_WIDTH", &vars).is_err());
        assert!(eval_size("INPUT_WIDTH - 640", &vars).is_err());
        assert!(eval_size("INPUT_WIDTH 2", &vars).is_err());
    }
}
