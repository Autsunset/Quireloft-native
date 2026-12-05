use encoding_rs::{Decoder, DecoderResult, UTF_8};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Gb18030,
    Gbk,
    Big5,
    ShiftJis,
    EucJp,
    EucKr,
    Windows1252,
    Macintosh,
    Windows1250,
    Windows1251,
    Koi8R,
    Windows1253,
    Windows1254,
    Windows1255,
    Windows1256,
    Windows1257,
    Windows1258,
    Windows874,
}

impl Encoding {
    pub const OPTIONS: [Self; 22] = [
        Self::Utf8,
        Self::Utf8Bom,
        Self::Utf16Le,
        Self::Utf16Be,
        Self::Gb18030,
        Self::Gbk,
        Self::Big5,
        Self::ShiftJis,
        Self::EucJp,
        Self::EucKr,
        Self::Windows1252,
        Self::Macintosh,
        Self::Windows1250,
        Self::Windows1251,
        Self::Koi8R,
        Self::Windows1253,
        Self::Windows1254,
        Self::Windows1255,
        Self::Windows1256,
        Self::Windows1257,
        Self::Windows1258,
        Self::Windows874,
    ];

    fn signature(bytes: &[u8]) -> Option<(Self, usize)> {
        match bytes {
            [0xef, 0xbb, 0xbf, ..] => Some((Self::Utf8Bom, 3)),
            [0xff, 0xfe, ..] => Some((Self::Utf16Le, 2)),
            [0xfe, 0xff, ..] => Some((Self::Utf16Be, 2)),
            _ => None,
        }
    }

    pub fn detect(bytes: &[u8]) -> (Self, usize) {
        if let Some(signature) = Self::signature(bytes) {
            signature
        } else if std::str::from_utf8(bytes).is_ok() {
            (Self::Utf8, 0)
        } else {
            (Self::Gb18030, 0)
        }
    }

    pub fn detect_stream(
        source: &mut (impl Read + Seek),
        buffer: &mut [u8],
        mut utf8_chunk: impl FnMut(&[u8]),
    ) -> io::Result<(Self, usize)> {
        let mut first = Vec::with_capacity(3);
        (&mut *source).take(3).read_to_end(&mut first)?;
        let result = if let Some(signature) = Self::signature(&first) {
            signature
        } else {
            source.rewind()?;
            let mut utf8 = UTF_8.new_decoder_without_bom_handling();
            let mut scratch = [0; 8192];
            loop {
                let count = source.read(buffer)?;
                if !valid_chunk(&mut utf8, &buffer[..count], &mut scratch, count == 0) {
                    break (Self::Gb18030, 0);
                }
                if count == 0 {
                    break (Self::Utf8, 0);
                }
                utf8_chunk(&buffer[..count]);
            }
        };
        source.rewind()?;
        Ok(result)
    }

    pub fn index_name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf8Bom => "utf-8-bom",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Gb18030 => "gb18030",
            Self::Gbk => "gbk",
            Self::Big5 => "big5",
            Self::ShiftJis => "shift_jis",
            Self::EucJp => "euc-jp",
            Self::EucKr => "euc-kr",
            Self::Windows1252 => "windows-1252",
            Self::Macintosh => "macintosh",
            Self::Windows1250 => "windows-1250",
            Self::Windows1251 => "windows-1251",
            Self::Koi8R => "koi8-r",
            Self::Windows1253 => "windows-1253",
            Self::Windows1254 => "windows-1254",
            Self::Windows1255 => "windows-1255",
            Self::Windows1256 => "windows-1256",
            Self::Windows1257 => "windows-1257",
            Self::Windows1258 => "windows-1258",
            Self::Windows874 => "windows-874",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Gb18030 => "GB18030",
            Self::Gbk => "GBK",
            Self::Big5 => "Big5",
            Self::ShiftJis => "Shift JIS",
            Self::EucJp => "EUC-JP",
            Self::EucKr => "EUC-KR",
            Self::Macintosh => "Mac Roman",
            Self::Koi8R => "KOI8-R",
            _ => self.index_name(),
        }
    }

    pub fn read(self, bytes: &[u8]) -> Result<String, String> {
        self.decode(&bytes[self.bom_len(bytes)..])
    }

    pub fn bom_len(self, bytes: &[u8]) -> usize {
        Self::signature(bytes)
            .filter(|(encoding, _)| {
                *encoding == self || (*encoding == Self::Utf8Bom && self == Self::Utf8)
            })
            .map_or(0, |(_, bytes)| bytes)
    }

    pub fn decode(self, bytes: &[u8]) -> Result<String, String> {
        let codec = match self {
            Self::Utf8 | Self::Utf8Bom => UTF_8,
            _ => encoding_rs::Encoding::for_label_no_replacement(self.index_name().as_bytes())
                .ok_or("不支持的文本编码。")?,
        };
        let text = codec
            .decode_without_bom_handling_and_without_replacement(bytes)
            .ok_or_else(|| format!("文件含有无效的 {} 字节。", self.label()))?;
        validate_text(&text)?;
        Ok(text.into_owned())
    }

    pub fn encode(self, text: &str, newline: &str, with_bom: bool) -> Result<Vec<u8>, String> {
        let text = normalize_lines(text);
        if newline == "\n" {
            self.encode_raw(&text, with_bom)
        } else {
            self.encode_raw(&text.replace('\n', newline), with_bom)
        }
    }

    pub fn encode_raw(self, text: &str, with_bom: bool) -> Result<Vec<u8>, String> {
        validate_text(text)?;
        let bytes = match self {
            Self::Utf8 | Self::Utf8Bom => {
                if with_bom && self == Self::Utf8Bom {
                    let mut bytes = Vec::with_capacity(text.len() + 3);
                    bytes.extend_from_slice(&[0xef, 0xbb, 0xbf]);
                    bytes.extend_from_slice(text.as_bytes());
                    bytes
                } else {
                    text.as_bytes().to_vec()
                }
            }
            Self::Utf16Le | Self::Utf16Be => {
                let endian = if self == Self::Utf16Le {
                    u16::to_le_bytes
                } else {
                    u16::to_be_bytes
                };
                let mut bytes = Vec::with_capacity(text.len());
                if with_bom {
                    bytes.extend_from_slice(&endian(0xfeff));
                }
                bytes.extend(text.encode_utf16().flat_map(endian));
                bytes
            }
            _ => {
                let bytes = quireloft_office::encode_legacy(text, self.index_name())?;
                if self.decode(&bytes)?.as_str() != text {
                    return Err(format!(
                        "{} 无法无损保存当前文本，请选择 Unicode 编码。",
                        self.label()
                    ));
                }
                bytes
            }
        };
        Ok(bytes)
    }
}

fn validate_text(text: &str) -> Result<(), String> {
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t' | '\u{c}'))
    {
        Err("文本含有不支持的控制字符。".into())
    } else {
        Ok(())
    }
}

fn valid_chunk(decoder: &mut Decoder, mut input: &[u8], output: &mut [u8], last: bool) -> bool {
    loop {
        let (result, count, _) = decoder.decode_to_utf8_without_replacement(input, output, last);
        match result {
            DecoderResult::InputEmpty => return true,
            DecoderResult::Malformed(_, _) => return false,
            DecoderResult::OutputFull => input = &input[count..],
        }
    }
}

pub fn normalize_lines(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_detection_handles_utf8_sequences_split_across_reads() {
        let mut text = io::Cursor::new("甲😀乙𠮷".as_bytes());
        let mut buffer = [0; 5];
        assert_eq!(
            Encoding::detect_stream(&mut text, &mut buffer, |_| {}).unwrap(),
            (Encoding::Utf8, 0)
        );
        assert_eq!(text.position(), 0);
        assert!(Encoding::Utf16Le.decode(&[0x00, 0xd8]).is_err());
        assert!(Encoding::Gb18030.decode(&[0x81]).is_err());
    }
}
