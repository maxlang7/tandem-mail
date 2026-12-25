// Runs in the reader's isolated world after a message loads and before it is
// shown. It reads every computed color once, then writes the changes, so the
// page lays out a single time.
(options) => {
    const { generation, original, dark, colors } = options;
    const root = document.documentElement;
    const body = document.body;
    if (!body || document.querySelector('meta[name="tandem-layout"]')?.content !== generation) return;
    const post = (name, value) =>
        window.webkit.messageHandlers[name].postMessage(`${generation}:${value}`);

    // OKLab keeps hue and perceived lightness independent of each other.
    const linear = (v) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
    const gamma = (v) => (v <= 0.0031308 ? v * 12.92 : 1.055 * v ** (1 / 2.4) - 0.055);
    const toLab = ([r, g, b]) => {
        [r, g, b] = [linear(r), linear(g), linear(b)];
        const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
        const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
        const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
        return [
            0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
            1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
            0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
        ];
    };
    const fromLab = ([L, a, b]) => {
        const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
        const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
        const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3;
        return [
            4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
            -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
            -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
        ].map((v) => Math.min(1, Math.max(0, gamma(Math.max(0, v)))));
    };
    const chroma = ([, a, b]) => Math.hypot(a, b);
    const luminance = ([r, g, b]) => 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    const contrast = (one, two) => {
        const [x, y] = [luminance(one), luminance(two)];
        return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
    };
    const same = (one, two) => one.every((v, i) => Math.abs(v - two[i]) < 0.002);
    const css = ([r, g, b], alpha = 1) =>
        `rgba(${Math.round(r * 255)},${Math.round(g * 255)},${Math.round(b * 255)},${alpha})`;
    const mix = (top, alpha, under) => top.map((v, i) => v * alpha + under[i] * (1 - alpha));
    const memo = (run) => {
        const known = new Map();
        return (...keys) => {
            const key = keys.join("|");
            let value = known.get(key);
            if (value === undefined) known.set(key, (value = run(...keys)));
            return value;
        };
    };
    const parse = memo((text) => {
        const parts = /^rgba?\(([\d.]+), ([\d.]+), ([\d.]+)(?:, ([\d.]+))?\)$/.exec(text);
        if (!parts) return { rgb: [0, 0, 0], alpha: 0 };
        return {
            rgb: [parts[1] / 255, parts[2] / 255, parts[3] / 255],
            alpha: parts[4] === undefined ? 1 : Number(parts[4]),
        };
    });
    const theme = Object.fromEntries(
        Object.entries(colors).map(([name, value]) => [name, value.map((v) => v / 255)]),
    );
    const surface = toLab(theme.surface);

    // Light paper becomes the app's surface. Strong and dark colors are the
    // sender's design, such as buttons and banners, and stay as they are.
    const mapFill = (rgb, wide) => {
        const lab = toLab(rgb);
        const strength = chroma(lab);
        if (lab[0] <= 0.6 || strength >= 0.14 || (strength >= 0.09 && lab[0] < 0.85)) return rgb;
        // A full-width pastel is the page behind the message. Matching the app
        // there avoids a differently shaded frame around every newsletter.
        if (strength < 0.03 && lab[0] >= (wide ? 0.85 : 0.94)) return theme.surface;
        if (!dark) return rgb.map((v, i) => v * theme.surface[i]);
        const tint = Math.min(1, 0.045 / Math.max(strength, 0.001));
        return fromLab([
            Math.min(0.45, surface[0] + 0.035 + Math.max(0, 0.94 - lab[0]) * 0.5),
            surface[1] + lab[1] * tint,
            surface[2] + lab[2] * tint,
        ]);
    };
    const mapText = (rgb, before, after, link) => {
        const was = contrast(rgb, before);
        // Preheaders hide text by matching the background. Keep them hidden.
        if (was < 1.15) return after;
        let lab = toLab(rgb);
        const hue = (Math.atan2(lab[2], lab[1]) * 180) / Math.PI;
        const strength = chroma(lab);
        if (link && strength > 0.09 && hue < -70 && hue > -120 && contrast(theme.accent, after) > 3) {
            return theme.accent;
        }
        const goal = Math.min(4.5, Math.max(3, was));
        if (strength < 0.04) {
            const pick = was >= 7 ? theme.ink : theme.muted;
            if (contrast(pick, after) >= goal) return pick;
        }
        const step = luminance(after) < 0.25 ? 0.03 : -0.03;
        for (let i = 0; i < 30 && contrast(fromLab(lab), after) < goal; i++) {
            lab = [Math.min(1, Math.max(0, lab[0] + step)), lab[1] * 0.98, lab[2] * 0.98];
        }
        return fromLab(lab);
    };
    const mapBorder = (rgb, before, after) => {
        const lab = toLab(rgb);
        if (contrast(rgb, before) < 1.03) return after;
        if (chroma(lab) >= 0.06) return rgb;
        return lab[0] > 0.7 ? theme.line : theme.muted;
    };

    const states = new Map();
    const pending = new Map();
    const sides = ["Top", "Right", "Bottom", "Left"];
    const placeholder = /data:,tandem-(\d+)/;
    const adapt = () => {
        const seen = [];
        const width = body.offsetWidth;
        for (const element of [body, ...body.querySelectorAll("*:not(br):not(style):not(wbr)")]) {
            const style = getComputedStyle(element);
            const image = style.backgroundImage;
            const waiting = image !== "none" && placeholder.exec(image);
            if (waiting && style.display !== "none") {
                const index = Number(waiting[1]);
                if (!pending.has(index)) pending.set(index, []);
                pending.get(index).push(element);
            }
            if (original) continue;
            const borders = [];
            for (const side of sides) {
                if (style[`border${side}Style`] !== "none" && style[`border${side}Width`] !== "0px") {
                    borders.push([side, style[`border${side}Color`]]);
                }
            }
            const fill = style.backgroundColor;
            const wide = fill !== "rgba(0, 0, 0, 0)" && element.offsetWidth >= width * 0.95;
            const shadow = style.textShadow !== "none";
            seen.push([element, style.color, fill, image !== "none", borders, wide, shadow]);
        }
        const outside = {
            before: [1, 1, 1], after: theme.surface, link: false, written: false, picture: false,
        };
        const writes = [];
        for (const [element, color, fill, picture, borders, wide, shadow] of seen) {
            const parent = states.get(element.parentElement) || outside;
            const { rgb, alpha } = parse(fill);
            const state = {
                before: parent.before, after: parent.after, written: parent.written,
                link: parent.link || (element.tagName === "A" && element.hasAttribute("href")),
            };
            if (alpha > 0) state.before = mix(rgb, alpha, parent.before);
            if (picture) {
                // Text over artwork was chosen for that artwork.
                state.after = state.before;
                if (!same(state.after, parent.after)) {
                    writes.push([element, "background-color", css(state.after)]);
                }
            } else if (alpha > 0) {
                const mapped = mapFill(rgb, wide);
                state.after = mix(mapped, alpha, parent.after);
                if (element === body && same(mapped, theme.surface)) {
                    writes.push([element, "background-color", "transparent"]);
                } else if (!same(mapped, rgb)) {
                    writes.push([element, "background-color", css(mapped, alpha)]);
                }
            }
            const moved = !same(state.before, state.after);
            if (moved) {
                for (const [side, value] of borders) {
                    const border = parse(value);
                    if (border.alpha === 0) continue;
                    const next = mapBorder(border.rgb, state.before, state.after);
                    if (!same(next, border.rgb)) {
                        writes.push([element, `border-${side.toLowerCase()}-color`, css(next, border.alpha)]);
                    }
                }
            }
            const speaks = element.tagName === "LI" || element.tagName === "IMG" ||
                Array.from(element.childNodes).some((node) => node.nodeType === 3 && node.data.trim());
            if (speaks) {
                const text = parse(color);
                const solid = mix(text.rgb, text.alpha, state.before);
                const next = !moved || text.alpha === 0
                    ? color
                    : css(mapText(solid, state.before, state.after, state.link));
                if (next !== color && (moved || state.written)) {
                    writes.push([element, "color", next]);
                    if (shadow) writes.push([element, "text-shadow", "none"]);
                    state.written = true;
                } else if (state.written) {
                    writes.push([element, "color", color]);
                }
            }
            states.set(element, state);
        }
        for (const [element, property, value] of writes) {
            element.style.setProperty(property, value, "important");
        }
    };

    // A transparent logo drawn for white paper can vanish on a dark surface.
    // Invert plain black artwork and put light paper behind anything colorful.
    const canvas = document.createElement("canvas");
    const size = 80;
    canvas.width = canvas.height = size;
    const brush = canvas.getContext("2d", { willReadFrequently: true });
    const rescue = (image) => {
        const state = states.get(image);
        if (original || !dark || !state || !image.naturalWidth || same(state.before, state.after)) return;
        brush.clearRect(0, 0, size, size);
        brush.drawImage(image, 0, 0, size, size);
        const { data } = brush.getImageData(0, 0, size, size);
        const behind = luminance(state.after);
        let clear = 0, drawn = 0, lost = 0, colorful = 0;
        for (let i = 0; i < data.length; i += 4) {
            if (data[i + 3] < 40) { clear++; continue; }
            if (data[i + 3] < 110) continue;
            const rgb = [data[i] / 255, data[i + 1] / 255, data[i + 2] / 255];
            drawn++;
            const light = luminance(rgb);
            if ((Math.max(light, behind) + 0.05) / (Math.min(light, behind) + 0.05) < 1.9) lost++;
            if (Math.max(...rgb) - Math.min(...rgb) > 0.16) colorful++;
        }
        if (clear < size || !drawn || lost / drawn < 0.25) return;
        if (colorful / drawn < 0.04) {
            image.style.setProperty("filter", "invert(1)", "important");
        } else if (image.clientWidth >= 40) {
            const paper = "rgb(235,229,212)";
            image.style.setProperty("background-color", paper, "important");
            image.style.setProperty("box-shadow", `0 0 0 5px ${paper}`, "important");
            image.style.setProperty("border-radius", "3px", "important");
        }
    };

    // Keep the sender's exact size, including one-pixel spacers, unless the
    // pane is too narrow for it.
    const squeezed = new Set();
    const fit = () => {
        for (const image of document.images) {
            const width = Number(image.getAttribute("width"));
            if (!(width > 1) || !image.hasAttribute("height")) continue;
            if (squeezed.has(image)) {
                image.style.removeProperty("height");
                squeezed.delete(image);
            }
            if (!image.style.height && image.clientWidth > 0 && image.clientWidth < width - 1) {
                image.style.height = "auto";
                squeezed.add(image);
            }
        }
        // Scale down a layout that is wider than the pane. There is no
        // horizontal scrollbar to reach the rest of it.
        body.style.zoom = "";
        const excess = root.scrollWidth / Math.max(1, root.clientWidth);
        if (excess > 1.02) body.style.zoom = String(Math.max(0.5, 1 / excess));
    };

    const report = () => {
        // The root wraps the body and its margins. Positioned content can reach
        // past both. A height beyond the document leaves the end unreachable.
        const box = body.getBoundingClientRect().height;
        const past = Math.max(0, body.scrollHeight - body.offsetHeight);
        const scale = body.offsetHeight ? box / body.offsetHeight : Number(body.style.zoom) || 1;
        post("height", Math.ceil(Math.max(1, root.getBoundingClientRect().height + past * scale)));
    };
    const settle = () => {
        const top = Number(root.getAttribute("data-tandem-scroll")) || 0;
        (document.scrollingElement || root).scrollTop = top;
        window.scrollTo(0, top);
        report();
    };
    globalThis.tandemAddImages = (images) => {
        for (const [index, uri] of images) {
            for (const image of document.querySelectorAll(`img[data-tandem-image="${index}"]`)) {
                // An empty address reports a failed download. Show the caption.
                image.toggleAttribute("data-tandem-failed", !uri);
                if (!uri) continue;
                image.addEventListener("load", () => { rescue(image); fit(); report(); }, { once: true });
                image.src = uri;
            }
            for (const element of (uri && pending.get(index)) || []) {
                const layers = getComputedStyle(element).backgroundImage
                    .replace(new RegExp(`data:,tandem-${index}(?!\\d)`, "g"), uri);
                element.style.setProperty("background-image", layers, "important");
            }
        }
        report();
    };

    adapt();
    for (const image of document.images) if (image.complete) rescue(image);
    fit();
    new ResizeObserver(report).observe(body);
    let width = window.innerWidth;
    window.addEventListener("resize", () => {
        if (window.innerWidth !== width) {
            width = window.innerWidth;
            fit();
        }
        settle();
    });
    settle();
    if (pending.size) post("images", Array.from(pending.keys()).join(","));
}
