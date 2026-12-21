# Nagame English messages. Use stable semantic keys, not UI text as identifiers.
# Keep complete sentences and named variables here, including plural variants.

menu-file = File

menu-navigate = Go

menu-sort = Sort

menu-view = View

open-image-menu = Open image…

open-folder-menu = Open folder…

save-as-menu = Save as…

settings-menu = Settings…

open-image = Open image

open-folder = Open folder

reload = Reload

save-as = Save as

copy-image = Copy image

copy-file-path = Copy file path

copy-path = Copy path

reveal-image-folder = Open image folder

previous-image = Previous image

next-image = Next image

skip-previous = Skip backward

skip-next = Skip forward

first-image = First image

last-image = Last image

previous-folder = Previous folder

next-folder = Next folder

previous-sibling = Previous sibling folder

next-sibling = Next sibling folder

parent-folder = Parent folder

sort-name = Sort by name

sort-modified = Sort by modified date

sort-size = Sort by size

sort-extension = Sort by extension

random = Random

reverse-order = Reverse order

image-info = Image information

zoom-in = Zoom in

zoom-out = Zoom out

fit-window = Fit to window

actual-size = Actual size

rotate-right = Rotate right

fullscreen = Fullscreen

manga = Manga mode

right-to-left = Read right to left

slideshow = Slideshow

settings = Settings

shortcut-previous = Previous image (follow reading direction)

shortcut-next = Next image (follow reading direction)

shortcut-advance = Advance (regardless of reading direction)

boundary-ask = Ask what to do

boundary-wrap = Wrap to the other end

boundary-folder = Go to the previous/next folder

boundary-stop = Stop at the boundary

name = Name

modified = Modified date

file-size = File size

extension = Extension

gpu-linear = GPU Linear (fast)

nearest = Nearest (preserve pixels)

bilinear = Bilinear

bicubic = Bicubic

color-dark = Dark (#181A1F)

color-black = Black (#000000)

color-gray = Gray (#404040)

color-white = White (#FFFFFF)

tab-navigation = Navigation & sorting

tab-display = Display & manga

tab-slideshow = Loading & slideshow

tab-keyboard = Keyboard

field-boundary = At the first or last image

field-previous-first = Open first image with Previous folder

field-parent-first = Open parent folders at the first image

field-sort = Sort images by

field-reverse = Reverse sort order

field-natural = Sort numbers in names naturally

field-skip = Images to skip

field-fit = Fit images when opened

field-upscale = Enlarge small images when fitting

field-lock-zoom = Keep zoom when browsing

field-background = Background color

field-manga = Manga mode (two-page spreads)

field-rtl = Read manga from right to left

field-landscape = Show landscape images alone

field-reverse-controls = Reverse left/right keys for right-to-left manga

field-interval = Slideshow interval (seconds)

field-prefetch = Prefetch nearby images

field-memory = Image memory limit

memory-auto = Automatic

field-wheel = Wheel zooms (Ctrl to browse)

field-compare-on-open = Enter comparison mode when an opened image has matching images

field-shrink = Downscaling filter

field-enlarge = Upscaling filter

enabled = Enabled

disabled = Disabled

press-key = Press a key…

unassigned = Unassigned

binding-help = Select an action, press Space, then press a key. Existing bindings are replaced. Esc cancels key capture.

settings-help = 1–4: tabs · ↑↓: items · Space: edit · List: Enter to select, Esc to cancel · Enter: save

reset-defaults = Restore defaults

cancel = Cancel

save-apply = Save and apply

close = Close

loader-stopped = The image loading worker stopped

resampler-stopped = The resampling worker stopped

path-copied = Path copied

image-copied = Image copied

memory-reduced = Memory is low: reduced the cache and read-ahead

no-open-image = No image is open

loading-info = Loading information…

loading = Loading…

status-open-hint = Ctrl+O to open an image · Drop a file or folder

resampling-fallback = { "    " }Filter: GPU (size limit)

resampling-pending = { "    " }Resampling…
resampling-texture-limit = { "    " }Filter: reduced to the GPU limit ({ $side })
resampling-texture-tiled = { "    " }Filter: GPU (tiled to fit the GPU limit of { $side })

empty-folder = No images in this folder

empty-hint = Open an image or drop it here

# key is the key assigned to opening an image (such as Ctrl+O).
empty-hint-key = Press { $key } to open an image, or drop it here

key-hint = ← → Browse    + − Zoom    F Fit    1 Actual size    R Rotate

last-image-prompt = Last image. Choose what to do next.

first-image-prompt = First image. Choose what to do next.

go-next-folder = Next folder

go-previous-folder = Previous folder

wrap-first = Back to first

wrap-last = Back to last

settings-path-missing = Cannot determine the settings directory

settings-path-invalid = Invalid settings path

frame-missing = Image frame is missing

spread-data-missing = Page image data is missing

image-data-missing = Image data is missing

no-frames = The image has no frames

# Loading failures (nagame_codec::Failure, src/failure.rs), shared by images and PDF files.
file-unreadable = The file could not be read
file-corrupt = The file is damaged or in a format that cannot be read
file-corrupt-detail = The file is damaged or in a format that cannot be read ({ $error })
nothing-to-show = There is nothing to show
decode-crashed = Loading stopped unexpectedly (it may have exceeded the memory limit)
decode-timeout = Loading did not finish in time
decoded-size-limit = The decoded size exceeds the limit ({ $limit } MiB)
save-size-limit = The GIF to save exceeds the size limit ({ $limit } MiB)
too-large = Too large to display
dimensions-invalid = Invalid dimensions
loading-cancelled = Loading was cancelled

save-extension = Choose an output extension: PNG/JPEG/GIF/BMP/WebP/TIFF/ICO

save-unsupported = Unsupported output format

save-path-invalid = Invalid output path

clipboard-input-failed = Cannot open clipboard input

supported-formats = Supported formats: PNG / JPEG / GIF / BMP / WebP / TIFF / ICO / ICNS / JPEG XL / AVIF / HEIF / HEIC / PDF

parent-missing = No parent folder

destination-missing = No destination folder

search-limit = Folder search limit reached

lanczos3 = Lanczos3

cli-help = Nagame
    Usage: nagame [IMAGE_PDF_OR_FOLDER]
           nagame BASELINE CURRENT [DIFF_IMAGE]  (open 2–3 images in comparison mode)

    Ctrl+O: open | Left/Right: browse | +/-: zoom | F: fit | 1: actual size
    R: rotate | F11: fullscreen | S: slideshow | Esc: stop / leave fullscreen
    Drag: pan | Wheel: browse | Ctrl+Wheel: zoom
    Up/Down: folders | Ctrl+Left/Right: siblings | Alt+Up: parent
    PageUp/PageDown, Home/End: scroll (Shift: horizontal)

current-color = Current color (#{ $color })

settings-row-count = { $count ->
        [one] One item · Scroll with the bar, wheel, or ↑↓
       *[other] { $count } items · Scroll with the bar, wheel, or ↑↓
    }

settings-read-error = Cannot read settings: { $error }

settings-save-error = Cannot save settings: { $error }

error-status = Error: { $error }

settings-error-status = Settings: { $error }

resampling-error = { "    " }Filter: { $error }
image-unshown = The GPU could not draw the image ({ $width }×{ $height }), for example because it exceeds the texture limit

window-open-error = Cannot open window: { $error }
window-open-no-display = no display server (WAYLAND_DISPLAY and DISPLAY are unset or empty)
window-open-headless-requested = GPUI_HEADLESS is set, so no display server is used

window-state-save-error = Cannot save window state: { $error }

window-state-restore-error = Cannot restore window position: { $error }

clipboard-tool-error = Image copying requires { $tool }: { $error }

clipboard-write-error = Cannot write to clipboard: { $error }

clipboard-copy-error = Image copy failed: { $error }

saved-image = Saved: { $path }

# File size on the information screen. size is approximate with a unit (such as 12.3 MB); bytes is exact and grouped.
info-file-size = { $size } ({ $bytes } bytes)
# File size under 1000 bytes. bytes is display text; count is the raw number, used only to select the plural.
info-file-size-bytes = { $count ->
        [one] { $bytes } byte
       *[other] { $bytes } bytes
    }

# Numbers on the information screen (sizes, frame counts) arrive as grouped strings, so they cannot select plurals.
image-information = File: { $path }

    Format: { $format }
    File size: { $file_size }
    Original image: { $original_width } × { $original_height }
    Displayed image: { $width } × { $height }
    Frames: { $frames }
    Pages displayed: { $pages }

    Export includes rotation and two-page spreads. Only GIF preserves all frames.

image-status = { $mode ->
        [fit] { $page_range } / { $total }    { $width } × { $height }    { $percent }% · Fit    { $filename }
        [slideshow] { $page_range } / { $total }    { $width } × { $height }    { $percent }%    { $filename }    ▶ Slideshow
        [fit-slideshow] { $page_range } / { $total }    { $width } × { $height }    { $percent }% · Fit    { $filename }    ▶ Slideshow
       *[normal] { $page_range } / { $total }    { $width } × { $height }    { $percent }%    { $filename }
    }

field-language = Language
language-ja = 日本語
language-en = English
language-system = System default

window-state-x11-not-found = Nagame X11 window was not found
window-state-directory-missing = Window state directory is missing

pdf-library-missing = PDFium, which is needed to display PDF files, was not found
helper-start-failed = The helper process could not be started
pdf-encrypted = Password-protected PDF files cannot be opened
pdf-page-error = The PDF page could not be rendered

# Numbers on the information screen (page numbers, sizes) arrive as grouped strings, so they cannot select plurals.
pdf-information = File: { $path }

    Format: PDF
    File size: { $file_size }
    Page: { $page } / { $total }
    Page size: { $page_width } × { $page_height } mm
    Displayed image: { $width } × { $height } ({ $dpi } DPI)
    Page type: { $kind ->
        [image] Image-based (rendered at the embedded image resolution)
       *[vector] Text or graphics (re-rendered for the display)
    }
    Pages displayed: { $pages }

    Export saves the page rendered at this resolution, including rotation and two-page spreads.

compare-mode = Comparison mode
compare-baseline = Baseline
compare-current = Current
compare-diff-image = Diff image
compare-layout-toggle = Toggle
compare-layout-side-by-side = Side by side
compare-layout-swipe = Swipe
compare-layout-overlay = Overlay
compare-layout-difference = Difference map
compare-swap = Swap baseline and current
compare-leave = Exit comparison mode

# Comparison bar shown below the menu bar only in comparison mode. Keys are shown separately.
compare-bar-threshold = Threshold
compare-bar-percent = { $percent }%
compare-bar-swap = Swap
compare-bar-reload = Reload
compare-bar-leave = Exit

compare-loading = Loading the images to compare…
compare-busy = Enter comparison mode after the image finishes loading
# File chooser shown when no matching image is found. compare-choose is the accept button (the dialog title is fixed).
compare-choose = Compare
compare-choose-current = No matching image was found. Choose the image to compare as the current one
compare-pdf = PDF files cannot be compared
compare-unsupported = This format cannot be compared: { $filename }
compare-extensionless = Files without an extension cannot be compared: { $filename }
compare-too-large = The images to compare are too large (needs { $required } MiB, limit { $limit } MiB)
compare-load-error = Could not load { $filename }: { $error }
compare-unavailable = Not available in comparison mode

# Status bar (readings). compare-status is followed by items that each start with four spaces.
# The layout and its adjustment are shown in the comparison bar.
# The number of differing pixels arrives as a grouped string, so the plural is selected by count.
compare-status = { $view ->
        [fit] { $width } × { $height }    { $percent }% · Fit
       *[normal] { $width } × { $height }    { $percent }%
    }
compare-status-identical = { "    " }No differences
compare-status-within-threshold = { "    " }No differences above the threshold
compare-status-differing = { $count ->
        [one] { "    " }{ $differing } differing pixel ({ $ratio }%)
       *[other] { "    " }{ $differing } differing pixels ({ $ratio }%)
    }
compare-status-max = { "    " }Max difference { $max }
compare-status-regions-omitted = { "    " }Differences too scattered to outline
compare-status-sizes = { "    " }Sizes differ (baseline { $baseline_width } × { $baseline_height }, current { $current_width } × { $current_height })
compare-status-files = { "    " }Baseline: { $baseline }    Current: { $current }
compare-status-files-diff = { "    " }Baseline: { $baseline }    Current: { $current }    Diff image: { $diff }

# Tag shown over the images in the overlay layout.
compare-overlay-label = Baseline + Current { $percent }%
