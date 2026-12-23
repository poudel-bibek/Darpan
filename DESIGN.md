# Darpan's design

How Darpan looks, moves, and talks, on its website and in every picture of it. Follow this when you add or
change a page. If a rule turns out to be wrong, change it here first and then in the code.

## The idea

**Two computers, side by side.** Darpan puts one computer on the screen of another, so its pictures show
exactly that: the app's own windows, on plain ground, with the same thing happening on both at once.

* Show the app doing something people will do with it. A picture that would suit any other product comes out.
* No scenery, photos, or patterns, and no theme borrowed from a place, a culture, or the meaning of the name.
* What's on the screens is ordinary: a budget, a to-do list, a training run, a talk.
* One idea in each picture. If it needs a caption to make sense, draw it again.

## Color

One hue does the work. It's the cobalt in the middle of the logo, and the app's own buttons use it too.

| Name | Light | Dark | For |
|---|---|---|---|
| Page | `#fbfbfd` | `#111319` | The background |
| Panel | `#f0f2f7` | `#1a1d26` | Cards and the footer |
| Ground | `#dce5fa` | `#222c4a` | Behind the windows in every picture, always flat |
| Ink | `#12172b` | `#e6e9f1` | Headings |
| Text | `#434a60` | `#b5bbca` | Everything you read |
| Quiet | `#5f677d` | `#939bae` | Dates, labels, and notes |
| Cobalt | `#2f5bd3` | `#6b93ff` | The main button, links (`#8dabff` in dark), and whatever is happening now |
| Green | `#1f9d5b` | `#46c07f` | A computer that's ready |
| Red | `#c23a44` | `#ff8c92` | Somebody refused |

* Gold and pink belong to the logo. Apart from those desktops, they appear nowhere else.
* Each desktop in a picture looks like its own system, so people know at once which one it is. Workstation is
  Ubuntu: aubergine to orange, with an aubergine terminal. Office PC is Windows 11: soft blue folds, with a pale
  taskbar. Home Mac is macOS: blue to violet to pink, with red, yellow, and green buttons. We draw all three
  ourselves and use nobody's wallpaper, logo, or app icons.
* The site follows the visitor's light or dark setting. In dark, no large area is white: paper in a picture
  is `#dde2ee`.
* Text has a contrast of at least 4.5 to 1 with what's behind it.

## Typography

**Schibsted Grotesk** sets everything (open license, kept in `docs/fonts/`, so a visit asks no one else). It's
plain and quick to read, and its capital I has feet, so nobody mistakes it for a small l in a password.

| Use | Size | Weight | Line height | Letter spacing |
|---|---|---|---|---|
| Page title | 40 to 68 px | 600 | 1.04 | −0.032 em |
| Section title | 28 to 42 px | 600 | 1.12 | −0.026 em |
| Panel title | 21 to 26 px | 600 | 1.25 | −0.016 em |
| Opening line | 18 to 21 px | 400 | 1.5 | −0.006 em |
| Text | 16 to 17 px | 400 | 1.6 | 0 |
| Notes and dates | 15 px | 400 | 1.5 | 0 |

* Three weights: 400 to read, 500 for buttons and labels, and 600 for titles.
* Typed things, such as commands and passwords, use the system's own fixed-width face.
* Titles are sentences with a full stop. No capitals for effect, no italics, and no word in another color.
* Lines stay under 75 characters. Numbers in a table sit to the right.

## Icons

One set, in `docs/_includes/icons.html`.

* Drawn on a 24 by 24 grid with one 1.75 line, round ends, and round corners. Never filled in.
* They take the color of the text beside them. Under 16 pixels, the line gets thicker (2.25) so they stay clear.
* An icon sits beside a word or inside a picture of the app. It never stands alone as decoration.
* No emoji, which look different on every system, and no other company's logo.
* The pointer is the one in the logo, white with a dark outline. It's the only pointer in any picture.
* The logo is used whole, with nothing added and no recoloring, and never smaller than 24 pixels
  except in a browser tab. `favicon.ico` and `apple-touch-icon.png` in `docs/` are drawn from it.

## Windows and shapes

* Every app window has the same frame: a pale title bar, three gray dots, and one soft shadow.
* Panels have 16-pixel corners, and pictures inside them 10. Buttons are fully round.
* When two computers appear together, they're the same size, on one line, each with its name above it.

## Motion

* Something moves only to show what Darpan does. Nothing drifts, floats, or loops for show.
* What happens on two computers happens on both at the same moment.
* A click takes 0.2 seconds, a window about 0.5, and a pointer about 0.8. Then it rests long enough to read.
* A picture plays only while it's on screen. With reduced motion on, or without JavaScript, it shows its
  finished state, which has to make sense by itself.

## Words

* Say what a person can do, in words they already use. Leave out protocols, class names, and test results.
* A number needs a measurement behind it, and each one says something a visitor cares about.
* Call the parts what the app calls them: Full App, Host Only, Connect, and Share this Mac.
* News belongs in the changelog. The homepage says what Darpan is, and doesn't change with each release.

## Before you publish

1. Look at every page in light and dark, on a phone and on a wide screen.
2. Open the homepage as a visitor on Mac, Windows, and Linux. The download section changes for each.
3. Turn on reduced motion and check that each picture still makes sense.
4. Measure what should line up. Don't judge it by eye.
5. Build the site and run `python3 scripts/check-site.py <built site>`.
