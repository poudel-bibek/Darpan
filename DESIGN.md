# Darpan's design

How Darpan looks, moves, and talks, on its website and in every picture of it. Follow this when you add or
change a page. If a rule turns out to be wrong, change it here first and then in the code.

## The idea

**Here and there.** Darpan joins two computers: the one in front of you and the one you're reaching. So
everything we make has two sides and a line between them. The light side is *here*. The deep blue side is
*there*. What matters is what crosses the line, and that it happens on both sides at the same moment.

This comes from what the app does, not from its name, a place, or another product's website. When you're
unsure about something, go back to it: what's here, what's there, and what crosses?

## Principles

1. **Show both sides.** A picture shows here and there at once. If it only shows one, ask what the other side
   is doing.
2. **Show the thing itself.** Real screens doing ordinary work: a budget, a to-do list, a training run. No
   scenery, photos, patterns, or decoration. A picture that would suit any other product comes out.
3. **Large enough to read.** A smaller screen gets fewer and larger things, never the same picture shrunk.
4. **Let people try it.** If something looks as if it can be opened, it opens. One tap, and nothing to learn.
5. **Say it once, plainly.** One idea in each picture and each paragraph. If it needs explaining, make it again.
6. **Be quiet when nobody's there.** Darpan does nothing until you connect. Its pictures stop when nobody is
   looking, and its pages ask no other server for anything.

## What makes it Darpan's

* **The line.** Every large picture is split exactly down the middle, and the text above it meets on the same
  line: the title on the left, the explanation on the right. The line is where the two colors touch. It's never
  drawn.
* **The row of computers.** Your computers stand side by side as whole screens, each with its name above it.
  The one you choose opens wide, and the others wait as slices. It's the first thing on the homepage.
* **The toolbar.** The menu is the app's own small dark toolbar, at the upper right, where the app has it.
* **The pointer.** The one in the logo, white with a dark outline. It's the only pointer in any picture.

## Color

Two sides, and one color for whatever you can press.

| Name | Light | Dark | For |
|---|---|---|---|
| Page | `#fbfbfd` | `#111319` | The background |
| Here | `#e9edf7` | `#262c3c` | Your side of a picture, and cards |
| There | `#17265f` | `#1b2d78` | The other side of a picture. Text on it is `#f2f5ff`, or `#b6c3f0` when quiet |
| Ink | `#12172b` | `#e6e9f1` | Headings |
| Text | `#434a60` | `#b5bbca` | Everything you read |
| Quiet | `#5a6278` | `#9fa7ba` | Dates, labels, and notes |
| Cobalt | `#2f5bd3` | `#6b93ff` | The main button, links (`#8dabff` in dark), and whatever is happening now |
| Green | `#1f9d5b` | `#46c07f` | A computer that's ready |
| Red | `#c23a44` | `#ff8c92` | Somebody refused |

* Both sides are flat. The only gradients are the desktops people see on the computers themselves.
* Those desktops look like their own systems, so people know at once which is which. Workstation is Ubuntu:
  aubergine to orange. Office PC is Windows 11: soft blue folds, with a pale taskbar. Home Mac is macOS: blue to
  violet to pink. We draw all three ourselves and use nobody's wallpaper, logo, or app icons.
* Gold and pink belong to the logo. Apart from those desktops, they appear nowhere else.
* What's chosen gets a soft shade. Never a thin colored line along the edge of a card, a column, or a row.
* The site follows the visitor's light or dark setting. In dark, no large area is white: paper in a picture
  is `#dde2ee`.
* Text has a contrast of at least 4.5 to 1 with what's behind it.

## Typography

**Schibsted Grotesk** sets everything (open license, kept in `docs/fonts/`, so a visit asks no one else). It's
plain and quick to read, and its capital I has feet, so nobody mistakes it for a small l in a password.

| Use | Size | Weight | Line height | Letter spacing |
|---|---|---|---|---|
| Page title | 36 to 72 px | 600 | 1.04 | −0.032 em |
| Section title | 28 to 42 px | 600 | 1.12 | −0.026 em |
| Card title | 18 to 22 px | 600 | 1.3 | −0.016 em |
| Opening line | 18 to 21 px | 400 | 1.5 | −0.006 em |
| Text | 16 to 18 px | 400 | 1.55 | 0 |
| Notes and dates | 15 px | 400 | 1.5 | 0 |

* Three weights: 400 to read, 500 for buttons and labels, and 600 for titles.
* Typed things, such as commands and passwords, use the system's own fixed-width face.
* Titles are sentences with a full stop. No capitals for effect, no italics, and no word in another color.
* Lines stay under 75 characters. Numbers in a table sit to the right.

## Phones

A phone is as important as a laptop, and it's where many people see Darpan first.

* No words in a picture are smaller than 9 pixels on any screen from 360 pixels up. If they would be, take
  something out.
* Anything to tap is at least 44 pixels tall in a picture, and 38 in a menu or a footer.
* When two sides don't fit next to each other, here goes above there.
* Darpan doesn't install on a phone, so the download section offers to send itself to a computer first.
* The toolbar scrolls away with the page. iPhone browsers can draw their own bar over one that's pinned.

## Icons

One set, in `docs/_includes/icons.html`.

* Drawn on a 24 by 24 grid with one 1.75 line, round ends, and round corners. Never filled in.
* They take the color of the text beside them. Under 16 pixels, the line gets thicker (2.25) so they stay clear.
* An icon sits beside a word or inside a picture of the app. It never stands alone as decoration.
* No emoji, which look different on every system, and no other company's logo.
* The logo is used whole, with nothing added and no recoloring, and never smaller than 24 pixels
  except in a browser tab. `favicon.ico` and `apple-touch-icon.png` in `docs/` are drawn from it.

## Shapes

* Pictures and cards have 16-pixel corners, and screens inside them about 10. Buttons are fully round.
* Two computers in one picture are the same size, on one line, each with its name above it.
* A shadow belongs to a window that floats over a desktop. Nothing else has one.

## Motion

* Something moves only to show what Darpan does. Nothing drifts, floats, or loops for show.
* What happens on two computers happens on both at the same moment.
* A click takes 0.2 seconds, a window about 0.5, and a pointer about 0.8. Then it rests long enough to read.
* A picture plays only while it's on screen. With reduced motion on, or without JavaScript, it shows its
  finished state, which has to make sense by itself.

## Words

* Say what a person can do, in words they already use. Leave out protocols, class names, and test results.
* Here and there are our words for the two computers. Use them before "local", "remote", "client", or "server".
* A number needs a measurement behind it, and it has to matter to a visitor without a footnote.
* Call the parts what the app calls them: Full App, Host Only, Connect, and Share this Mac.
* News belongs in the changelog. The homepage says what Darpan is, and doesn't change with each release.

## Before you publish

1. Look at every page in light and dark, on a phone and on a wide screen.
2. Open the homepage as a visitor on Mac, Windows, Linux, and a phone. The download section changes for each.
3. Turn on reduced motion and check that each picture still makes sense.
4. Measure what should line up, and the smallest words in each picture. Don't judge them by eye.
5. Build the site and run `python3 scripts/check-site.py <built site>`.
