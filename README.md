# mdv

A keyboard-driven markdown viewer for the terminal

<img width="641" height="360" alt="output" src="https://github.com/user-attachments/assets/9f0002ec-4373-4352-a574-e56bdc424afb" />

*1.3MB binary - 3.8MB ram used in the preview*

## Features

- Folder tree browser
- Renders CommonMark markdown
- Search inside documents
- Link navigation with Tab / Shift-Tab; `Enter` opens web links in the system browser; `y` copies the URL to the clipboard
- Watches files for changes

## Installation

```bash
cargo install --path .
```

## Usage

```
mdv [OPTIONS] [FILE]

ARGS:
    [FILE]    Markdown file to render ('-' reads from stdin).
              Omit to open the interactive file browser.

OPTIONS:
    -h, --help        Show this help message
    -V, --version     Show version
    -w, --width <N>   Word-wrap column (default: terminal width − 4)
    -a, --all         Show hidden files in the browser
```

## Key bindings

### Browser

| Key | Action |
|-----|--------|
| `j` / `k` / `↑` / `↓` | Navigate |
| `h` / `←` | Collapse folder |
| `l` / `→` / `Enter` | Expand folder / open file |
| `J` / `K` | Jump 5 |
| `/` | Search across all files |
| `Esc` | Clear search / back to tree |
| `b` | Toggle hidden files |
| `r` | Refresh file list |
| `?` | Show all key bindings |
| `q` / `Ctrl-C` | Quit |

### Document viewer

| Key | Action |
|-----|--------|
| `j` / `k` / `↑` / `↓` | Scroll |
| `J` / `K` | Jump 5 lines |
| `Ctrl-d` / `Ctrl-u` | Half page down / up |
| `g` / `G` | Top / bottom |
| `Tab` / `Shift-Tab` | Next / prev link |
| `Enter` | Open selected link in browser |
| `y` | Copy selected link URL to clipboard |
| `/` | Search in document |
| `n` / `N` | Next / prev match |
| `S` | Section outline (navigate and jump) |
| `Esc` / `q` | Back to browser |

*Hold shift + drag mouse to select in most terminals*

## License

See [LICENSE](LICENSE)
