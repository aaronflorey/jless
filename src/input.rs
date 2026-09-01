use std::io;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton as CrosstermMouseButton, MouseEvent as CrosstermMouseEvent, MouseEventKind,
};

use crate::follow::FollowEvent;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Backspace,
    Down,
    End,
    Esc,
    F(u8),
    Home,
    Left,
    PageDown,
    PageUp,
    Right,
    Up,
    Char(char),
    Ctrl(char),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    WheelDown,
    WheelUp,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MouseEvent {
    Press(MouseButton, u16, u16),
}

pub fn get_input() -> impl Iterator<Item = io::Result<TuiEvent>> {
    std::iter::from_fn(|| Some(read_terminal_event()))
}

pub fn get_input_with_stream(
    receiver: Receiver<FollowEvent>,
) -> impl Iterator<Item = io::Result<TuiEvent>> {
    let mut stream_open = true;

    std::iter::from_fn(move || loop {
        match event::poll(Duration::ZERO) {
            Ok(true) => return Some(read_terminal_event()),
            Ok(false) => {}
            Err(err) => return Some(Err(err)),
        }

        if stream_open {
            match receiver.try_recv() {
                Ok(event) => return Some(Ok(TuiEvent::Follow(event))),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => stream_open = false,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        match event::poll(Duration::from_millis(50)) {
            Ok(true) => return Some(read_terminal_event()),
            Ok(false) => {}
            Err(err) => return Some(Err(err)),
        }
    })
}

fn read_terminal_event() -> io::Result<TuiEvent> {
    loop {
        match event::read()? {
            Event::Key(key_event) => {
                if key_event.kind == KeyEventKind::Release {
                    continue;
                }

                return Ok(TuiEvent::KeyEvent(map_key_event(key_event)));
            }
            Event::Mouse(mouse_event) => {
                if let Some(mouse_event) = map_mouse_event(mouse_event) {
                    return Ok(TuiEvent::MouseEvent(mouse_event));
                }
            }
            Event::Resize(_, _) => return Ok(TuiEvent::WinChEvent),
            other => return Ok(TuiEvent::Unknown(format!("{other:?}"))),
        }
    }
}

fn map_key_event(key_event: KeyEvent) -> Key {
    if key_event.modifiers.contains(KeyModifiers::CONTROL) {
        if let KeyCode::Char(ch) = key_event.code {
            return Key::Ctrl(ch);
        }
    }

    match key_event.code {
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Down => Key::Down,
        KeyCode::End => Key::End,
        KeyCode::Esc => Key::Esc,
        KeyCode::F(n) => Key::F(n),
        KeyCode::Home => Key::Home,
        KeyCode::Left => Key::Left,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Enter => Key::Char('\n'),
        KeyCode::Char(ch) => Key::Char(ch),
        _ => Key::Esc,
    }
}

fn map_mouse_event(mouse_event: CrosstermMouseEvent) -> Option<MouseEvent> {
    let button = match mouse_event.kind {
        MouseEventKind::Down(button) => match button {
            CrosstermMouseButton::Left => MouseButton::Left,
            CrosstermMouseButton::Right | CrosstermMouseButton::Middle => return None,
        },
        MouseEventKind::ScrollDown => MouseButton::WheelDown,
        MouseEventKind::ScrollUp => MouseButton::WheelUp,
        _ => return None,
    };

    Some(MouseEvent::Press(
        button,
        mouse_event.column.saturating_add(1),
        mouse_event.row.saturating_add(1),
    ))
}

#[derive(Debug)]
pub enum TuiEvent {
    WinChEvent,
    KeyEvent(Key),
    MouseEvent(MouseEvent),
    Follow(FollowEvent),
    Unknown(String),
}
