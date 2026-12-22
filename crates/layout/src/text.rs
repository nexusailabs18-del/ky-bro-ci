use crate::geom::{Rect, Point, Size};
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct TextLayout {
    pub runs: Vec<TextRun>,
    pub bounds: Rect,
    pub ascent: f32,
    pub descent: f32,
    pub leading: f32,
}

impl TextLayout {
    pub fn new(font_style: &crate::box_tree::FontStyle, font_metrics: &FontMetrics) -> Self {
        Self {
            runs: Vec::new(),
            bounds: Rect::zero(),
            ascent: font_metrics.ascent,
            descent: font_metrics.descent,
            leading: font_metrics.leading,
        }
    }

    pub fn measure(&self, _font_style: &crate::box_tree::FontStyle) -> f32 {
        self.runs.iter().map(|r| r.advance_width).sum()
    }

    pub fn add_run(&mut self, run: TextRun) {
        self.bounds.width += run.advance_width;
        self.bounds.height = self.bounds.height.max(run.ascent + run.descent);
        self.runs.push(run);
    }

    pub fn layout(&mut self, text: &str, font_style: &crate::box_tree::FontStyle, font_metrics: &FontMetrics) {
        let shaped = ShapedText::shape(text, font_style, font_metrics);
        for run in shaped.runs {
            self.add_run(run);
        }
    }
}

#[derive(Debug, Clone)]
pub struct TextRun {
    pub text: String,
    pub font: FontStyle,
    pub glyphs: Vec<Glyph>,
    pub advance_width: f32,
    pub ascent: f32,
    pub descent: f32,
    pub direction: Direction,
    pub script: Script,
    pub language: Option<String>,
}

impl TextRun {
    pub fn new(text: String, font: FontStyle) -> Self {
        Self {
            text,
            font,
            glyphs: Vec::new(),
            advance_width: 0.0,
            ascent: 0.0,
            descent: 0.0,
            direction: Direction::LeftToRight,
            script: Script::Latin,
            language: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Glyph {
    pub id: u32,
    pub position: Point,
    pub advance: f32,
    pub cluster: u32,
}

#[derive(Debug, Clone)]
pub struct ShapedText {
    pub runs: Vec<TextRun>,
}

impl ShapedText {
    pub fn shape(text: &str, font_style: &crate::box_tree::FontStyle, font_metrics: &FontMetrics) -> Self {
        let mut runs = Vec::new();

        let mut run = TextRun::new(text.to_string(), FontStyle::from(font_style.clone()));
        let char_width = font_style.size * 0.6;
        run.advance_width = text.chars().count() as f32 * char_width;
        run.ascent = font_metrics.ascent;
        run.descent = font_metrics.descent;

        runs.push(run);

        Self { runs }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FontMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub leading: f32,
    pub line_gap: f32,
    pub x_height: f32,
    pub cap_height: f32,
    pub units_per_em: u16,
    pub underline_position: f32,
    pub underline_thickness: f32,
}

impl FontMetrics {
    pub fn from_face(_face: &()) -> Self {
        Self {
            ascent: 12.0,
            descent: 4.0,
            leading: 2.0,
            line_gap: 2.0,
            x_height: 8.0,
            cap_height: 10.0,
            units_per_em: 1000,
            underline_position: -2.0,
            underline_thickness: 1.0,
        }
    }

    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent + self.leading
    }
}

pub struct LineBreaker {
    pub max_width: f32,
    pub font_metrics: FontMetrics,
}

impl LineBreaker {
    pub fn new(max_width: f32, font_metrics: FontMetrics) -> Self {
        Self { max_width, font_metrics }
    }

    pub fn break_lines(&self, text: &str, font_style: &crate::box_tree::FontStyle) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut current_line = String::new();
        let mut current_width = 0.0;

        let char_width = font_style.size * 0.6;
        let space_width = char_width;

        for word in text.split_whitespace() {
            let word_width = word.chars().count() as f32 * char_width;
            if current_width + word_width > self.max_width && !current_line.is_empty() {
                lines.push(Line {
                    text: current_line.trim().to_string(),
                    width: current_width,
                    ascent: self.font_metrics.ascent,
                    descent: self.font_metrics.descent,
                });
                current_line = String::new();
                current_width = 0.0;
            }
            current_line.push_str(word);
            current_line.push(' ');
            current_width += word_width + space_width;
        }

        if !current_line.is_empty() {
            lines.push(Line {
                text: current_line.trim().to_string(),
                width: current_width,
                ascent: self.font_metrics.ascent,
                descent: self.font_metrics.descent,
            });
        }

        lines
    }
}

#[derive(Debug, Clone)]
pub struct Line {
    pub text: String,
    pub width: f32,
    pub ascent: f32,
    pub descent: f32,
}

pub struct BidirectionalText;

impl BidirectionalText {
    pub fn reorder(runs: &mut [TextRun]) {
        for run in runs {
            if run.direction == Direction::RightToLeft {
                run.glyphs.reverse();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FontStyle {
    pub family: String,
    pub size: f32,
    pub weight: crate::box_tree::FontWeight,
    pub style: crate::box_tree::FontStyleType,
    pub stretch: crate::box_tree::FontStretch,
    pub line_height: f32,
    pub letter_spacing: f32,
    pub word_spacing: f32,
}

impl Default for FontStyle {
    fn default() -> Self {
        Self {
            family: "serif".to_string(),
            size: 16.0,
            weight: crate::box_tree::FontWeight::Normal,
            style: crate::box_tree::FontStyleType::Normal,
            stretch: crate::box_tree::FontStretch::Normal,
            line_height: 1.2,
            letter_spacing: 0.0,
            word_spacing: 0.0,
        }
    }
}

impl From<crate::box_tree::FontStyle> for FontStyle {
    fn from(fs: crate::box_tree::FontStyle) -> Self {
        Self {
            family: fs.family,
            size: fs.size,
            weight: fs.weight,
            style: fs.style,
            stretch: fs.stretch,
            line_height: fs.line_height,
            letter_spacing: fs.letter_spacing,
            word_spacing: fs.word_spacing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    LeftToRight,
    RightToLeft,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Script {
    Latin,
    Arabic,
    Hebrew,
    Common,
}

pub struct FontCache {
    faces: HashMap<String, ()>,
}

impl FontCache {
    pub fn new() -> Self {
        Self { faces: HashMap::new() }
    }

    pub fn get_face(&self, _family: &str) -> Option<&()> {
        None
    }

    pub fn load_face(&mut self, family: String, _data: Vec<u8>) -> Option<()> {
        self.faces.insert(family, ());
        Some(())
    }
}

impl Default for FontCache {
    fn default() -> Self {
        Self::new()
    }
}