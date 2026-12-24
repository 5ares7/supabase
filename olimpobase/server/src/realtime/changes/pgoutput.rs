//! Decoder for the `pgoutput` logical replication format, protocol version 1.
//! Input comes from the server but is still bounds checked: a bug or a new
//! message type must produce an error, never a panic.

#[derive(Debug, thiserror::Error, PartialEq)]
#[error("cannot decode replication message: {0}")]
pub struct DecodeError(&'static str);

impl DecodeError {
    pub const TIMESTAMP: Self = Self("commit time out of range");
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub type_oid: u32,
    /// Part of the replica identity.
    pub key: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Relation {
    pub id: u32,
    pub schema: String,
    pub name: String,
    pub columns: Vec<Column>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    Null,
    /// A large value that the update did not touch and Postgres did not send.
    Unchanged,
    Text(String),
}

pub type Tuple = Vec<Datum>;

/// The previous version of a row.
#[derive(Debug, PartialEq)]
pub struct Old {
    /// Only the replica identity columns are meaningful.
    pub key_only: bool,
    pub tuple: Tuple,
}

#[derive(Debug, PartialEq)]
pub enum Message {
    /// Commit time in microseconds since 2000-01-01.
    Begin {
        committed_at: i64,
    },
    Relation(Relation),
    Insert {
        relation: u32,
        new: Tuple,
    },
    Update {
        relation: u32,
        old: Option<Old>,
        new: Tuple,
    },
    Delete {
        relation: u32,
        old: Old,
    },
    /// Commit, origin, type and truncate carry nothing we deliver.
    Ignored,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        let (head, tail) = self.0.split_at_checked(len).ok_or(DecodeError("truncated"))?;
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        self.take(N)?.try_into().map_err(|_| DecodeError("truncated"))
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    fn text(&mut self, bytes: &'a [u8]) -> Result<String, DecodeError> {
        std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| DecodeError("not UTF-8"))
    }

    fn cstring(&mut self) -> Result<String, DecodeError> {
        let end = self.0.iter().position(|b| *b == 0).ok_or(DecodeError("unterminated string"))?;
        let bytes = self.take(end)?;
        self.take(1)?;
        self.text(bytes)
    }

    fn tuple(&mut self) -> Result<Tuple, DecodeError> {
        let count = self.u16()?;
        let mut tuple = Vec::new();
        for _ in 0..count {
            tuple.push(match self.u8()? {
                b'n' => Datum::Null,
                b'u' => Datum::Unchanged,
                b't' => {
                    let len = usize::try_from(self.u32()?).map_err(|_| DecodeError("value too long"))?;
                    let bytes = self.take(len)?;
                    Datum::Text(self.text(bytes)?)
                }
                _ => return Err(DecodeError("unknown value kind")),
            });
        }
        Ok(tuple)
    }

    fn relation(&mut self) -> Result<Relation, DecodeError> {
        let id = self.u32()?;
        let schema = match self.cstring()? {
            s if s.is_empty() => "pg_catalog".to_owned(),
            s => s,
        };
        let name = self.cstring()?;
        self.u8()?; // replica identity setting
        let count = self.u16()?;
        let mut columns = Vec::new();
        for _ in 0..count {
            let key = self.u8()? & 1 == 1;
            let name = self.cstring()?;
            let type_oid = self.u32()?;
            self.u32()?; // type modifier
            columns.push(Column { name, type_oid, key });
        }
        Ok(Relation { id, schema, name, columns })
    }
}

pub fn decode(data: &[u8]) -> Result<Message, DecodeError> {
    let mut reader = Reader(data);
    Ok(match reader.u8()? {
        b'B' => {
            reader.i64()?; // final LSN
            Message::Begin { committed_at: reader.i64()? }
        }
        b'R' => Message::Relation(reader.relation()?),
        b'I' => {
            let relation = reader.u32()?;
            if reader.u8()? != b'N' {
                return Err(DecodeError("insert without a new tuple"));
            }
            Message::Insert { relation, new: reader.tuple()? }
        }
        b'U' => {
            let relation = reader.u32()?;
            let mut marker = reader.u8()?;
            let mut old = None;
            if marker == b'K' || marker == b'O' {
                old = Some(Old { key_only: marker == b'K', tuple: reader.tuple()? });
                marker = reader.u8()?;
            }
            if marker != b'N' {
                return Err(DecodeError("update without a new tuple"));
            }
            Message::Update { relation, old, new: reader.tuple()? }
        }
        b'D' => {
            let relation = reader.u32()?;
            let marker = reader.u8()?;
            if marker != b'K' && marker != b'O' {
                return Err(DecodeError("delete without an old tuple"));
            }
            Message::Delete { relation, old: Old { key_only: marker == b'K', tuple: reader.tuple()? } }
        }
        b'C' | b'O' | b'Y' | b'T' => Message::Ignored,
        _ => return Err(DecodeError("unknown message type")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation_message() -> Vec<u8> {
        let mut m = vec![b'R'];
        m.extend(7_u32.to_be_bytes());
        m.extend(b"public\0t\0d");
        m.extend(2_u16.to_be_bytes());
        for (flags, name, oid) in [(1_u8, "id", 23_u32), (0, "body", 25)] {
            m.push(flags);
            m.extend(name.as_bytes());
            m.push(0);
            m.extend(oid.to_be_bytes());
            m.extend((-1_i32).to_be_bytes());
        }
        m
    }

    fn update_message() -> Vec<u8> {
        let mut m = vec![b'U'];
        m.extend(7_u32.to_be_bytes());
        m.push(b'K');
        m.extend(1_u16.to_be_bytes());
        m.extend([b't', 0, 0, 0, 1, b'5']);
        m.push(b'N');
        m.extend(3_u16.to_be_bytes());
        m.extend([b'n', b'u', b't', 0, 0, 0, 2, b'h', b'i']);
        m
    }

    #[test]
    fn decodes_relations_and_rows() {
        let Ok(Message::Relation(relation)) = decode(&relation_message()) else { panic!("relation") };
        assert_eq!((relation.id, relation.schema.as_str(), relation.name.as_str()), (7, "public", "t"));
        assert_eq!(relation.columns[0], Column { name: "id".into(), type_oid: 23, key: true });
        let Ok(Message::Update { old, new, .. }) = decode(&update_message()) else { panic!("update") };
        assert_eq!(old, Some(Old { key_only: true, tuple: vec![Datum::Text("5".into())] }));
        assert_eq!(new, [Datum::Null, Datum::Unchanged, Datum::Text("hi".into())]);
        assert_eq!(decode(b"C"), Ok(Message::Ignored));
    }

    #[test]
    fn every_truncation_is_an_error() {
        for message in [relation_message(), update_message()] {
            for len in 0..message.len() {
                assert!(decode(&message[..len]).is_err(), "prefix of {len} bytes");
            }
        }
        assert!(decode(b"Z").is_err());
        // A huge declared length must not allocate or panic.
        assert!(decode(&[b'I', 0, 0, 0, 1, b'N', 0, 1, b't', 255, 255, 255, 255]).is_err());
    }
}
