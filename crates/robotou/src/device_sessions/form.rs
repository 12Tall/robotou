use super::*;

#[derive(Debug)]
pub(super) struct Form {
    pub(super) serial: bool,
    pub(super) values: Vec<String>,
    pub(super) original: Option<usize>,
    pub(super) choices: Option<Vec<String>>,
    cursor: Option<usize>,
}

pub(super) enum ResultKey {
    Stay,
    Save(bool),
    Back,
}

impl Form {
    pub(super) fn new(serial: bool) -> Self {
        let fields: &[&str] = if serial {
            &["", "", "115200", "8", "none", "1", "none"]
        } else {
            &["", "", "23"]
        };
        Self {
            serial,
            values: fields.iter().map(|s| s.to_string()).collect(),
            original: None,
            choices: None,
            cursor: None,
        }
    }
    pub(super) fn existing(i: usize, profile: &Profile) -> Self {
        let mut form = Self::new(matches!(profile.endpoint, Endpoint::Serial { .. }));
        form.original = Some(i);
        form.values = match &profile.endpoint {
            Endpoint::Telnet { host, port } => {
                vec![profile.name.clone(), host.clone(), port.to_string()]
            }
            Endpoint::Serial {
                device,
                baud,
                bits,
                parity,
                stop,
                flow,
            } => vec![
                profile.name.clone(),
                device.clone(),
                baud.to_string(),
                bits.to_string(),
                parity.clone(),
                stop.to_string(),
                flow.clone(),
            ],
        };
        form
    }
    fn labels(&self) -> &'static [&'static str] {
        if self.serial {
            &[
                "Profile name",
                "Serial port",
                "Baud rate",
                "Data bits",
                "Parity",
                "Stop bits",
                "Flow control",
            ]
        } else {
            &["Profile name", "Host", "Port"]
        }
    }
    fn options(&self, i: usize) -> &'static [&'static str] {
        match i {
            3 => &["5", "6", "7", "8"],
            4 => &["none", "odd", "even"],
            5 => &["1", "2"],
            6 => &["none", "xon/xoff", "rts/cts"],
            _ => &[],
        }
    }
    fn cycle(&mut self, i: usize, back: bool) {
        let choices = self.options(i);
        let n = choices.len();
        let current = choices
            .iter()
            .position(|v| *v == self.values[i])
            .unwrap_or(0);
        self.values[i] = choices[(current + if back { n - 1 } else { 1 }) % n].into();
    }
    pub(super) fn header(&self, i: usize) -> String {
        if self.choices.is_some() {
            return tr("Select serial port").into();
        }
        if !self.serial {
            return tr("Telnet is unencrypted. Use only on trusted networks.").into();
        }
        if i == 1 {
            return tr("Ctrl+Space lists local serial ports").into();
        }
        tr("Serial settings").into()
    }
    pub(super) fn rows(&self, selected: usize) -> Vec<String> {
        if let Some(choices) = &self.choices {
            return choices.clone();
        }
        let mut rows = vec![];
        for (i, label) in self.labels().iter().enumerate() {
            let mut v = self.values[i].clone();
            if i >= 3 {
                v = format!("◀ {v} ▶");
            } else if i == selected {
                v.insert(self.cursor.unwrap_or(v.len()), '▏');
            }
            rows.push(format!("{}   {v}", tr(label)));
        }
        if self.serial {
            rows.push(format!("… {}", tr("Select serial port")));
        }
        for text in ["Save and connect", "Save", "Cancel"] {
            rows.push(format!("[ {} ]", tr(text)));
        }
        rows
    }
    pub(super) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.choices.is_some() {
            return vec![
                ("↑↓", "choose"),
                ("Tab", "accept"),
                ("F5", "refresh"),
                ("Esc", "cancel"),
            ];
        }
        let mut keys = vec![
            ("Ctrl+S", "Save"),
            ("Enter", "Save and connect"),
            ("Tab", "next field"),
        ];
        if self.serial {
            keys.extend([("Ctrl+Space", "Select serial port"), ("←→", "change")]);
        }
        keys.push(("Esc", "cancel"));
        keys
    }
    pub(super) fn profile(&self) -> Result<Profile, (usize, String)> {
        let v = &self.values;
        let name = v[0].trim();
        if !valid_name(name) {
            return Err((0, t!("Enter a profile name (1–80 characters).")));
        }
        let address = v[1].trim().to_string();
        let endpoint = if self.serial {
            if !device::valid_device(&address) {
                return Err((
                    1,
                    t!("Use a local serial port such as COM3 or /dev/ttyUSB0."),
                ));
            }
            let baud = v[2]
                .parse::<u32>()
                .ok()
                .filter(|b| *b > 0)
                .ok_or_else(|| (2, t!("Enter a positive baud rate.")))?;
            Endpoint::Serial {
                device: address,
                baud,
                bits: v[3].parse().unwrap(),
                parity: v[4].clone(),
                stop: v[5].parse().unwrap(),
                flow: v[6].clone(),
            }
        } else {
            let port = v[2]
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| (2, t!("Enter a port from 1 to 65535.")))?;
            let host = address
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(&address);
            let endpoint = Endpoint::Telnet {
                host: host.into(),
                port,
            };
            if !endpoint.valid() {
                return Err((1, t!("Enter a hostname or IP address without credentials.")));
            }
            endpoint
        };
        Ok(Profile {
            name: name.into(),
            endpoint,
        })
    }
    pub(super) fn insert(&mut self, i: usize, text: &str) {
        if self.choices.is_some() || i >= 3 {
            return;
        }
        let v = &mut self.values[i];
        let at = self.cursor.unwrap_or(v.len());
        let extra: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(512usize.saturating_sub(v.chars().count()))
            .collect();
        v.insert_str(at, &extra);
        self.cursor = Some(at + extra.len());
    }
    fn ports(&mut self, row: &mut usize) -> Result<(), String> {
        let list = device::ports().map_err(|e| e.to_string())?;
        if list.is_empty() {
            return Err(t!("No serial ports found. Enter the device name manually."));
        }
        *row = list.iter().position(|v| v == &self.values[1]).unwrap_or(0);
        self.choices = Some(list);
        Ok(())
    }
    pub(super) fn focus_changed(&mut self) {
        self.cursor = None;
    }
    pub(super) fn input(
        &mut self,
        row: &mut usize,
        key: KeyEvent,
        click: bool,
    ) -> Result<ResultKey, String> {
        use KeyCode::*;
        use ResultKey::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let i = *row;
        if let Some(list) = &self.choices {
            match key.code {
                Up => *row = i.saturating_sub(1),
                Down => *row = (i + 1).min(list.len() - 1),
                Esc | Tab | Enter => {
                    if key.code != Esc {
                        self.values[1] = list[i].clone();
                    }
                    *row = 1;
                    self.choices = None;
                    self.cursor = None;
                }
                F(5) => self.ports(row)?,
                _ => (),
            }
            return Ok(Stay);
        }
        let buttons = self.values.len() + usize::from(self.serial);
        let count = buttons + 3;
        if ctrl && key.code == Char('s') {
            return Ok(Save(false));
        }
        if self.serial
            && (ctrl && key.code == Char(' ')
                || key.code == F(5)
                || key.code == Enter && i == self.values.len())
        {
            self.ports(row)?;
            return Ok(Stay);
        }
        match key.code {
            Esc => return Ok(Back),
            Up | BackTab => *row = (i + count - 1) % count,
            Tab if key.modifiers.contains(KeyModifiers::SHIFT) => *row = (i + count - 1) % count,
            Down | Tab => *row = (i + 1) % count,
            Enter if i == buttons + 2 => return Ok(Back),
            Enter if i >= buttons => return Ok(Save(i == buttons)),
            Left | Right | Enter | Char(' ') if (3..self.values.len()).contains(&i) => {
                self.cycle(i, key.code == Left)
            }
            Enter if !click => return Ok(Save(true)),
            Char(c)
                if key
                    .modifiers
                    .intersection(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    .is_empty() =>
            {
                self.insert(i, &c.to_string())
            }
            _ if i < 3 => {
                let value = &mut self.values[i];
                let at = self.cursor.unwrap_or(value.len());
                let before = value[..at].char_indices().next_back().map_or(0, |(p, _)| p);
                let next = at + value[at..].chars().next().map_or(0, char::len_utf8);
                match key.code {
                    Backspace => {
                        value.replace_range(before..at, "");
                        self.cursor = Some(before);
                    }
                    Delete => {
                        value.replace_range(at..next, "");
                    }
                    Home => self.cursor = Some(0),
                    End => self.cursor = None,
                    Left => self.cursor = Some(before),
                    Right => self.cursor = Some(next),
                    Char('u') if ctrl => {
                        value.clear();
                        self.cursor = None;
                    }
                    _ => (),
                }
            }
            _ => (),
        }
        if *row != i {
            self.cursor = None;
        }
        Ok(Stay)
    }
}
