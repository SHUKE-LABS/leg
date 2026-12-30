package com.shukelabs.leghost.bridge;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;

/**
 * Strict JSON, and its RFC 8785 canonical form.
 *
 * <p>A value is a {@code Map}, a {@code List}, a {@code String}, a {@code Boolean}, a
 * {@code Long}, a {@code Double}, or {@code null}. A number is a {@code Long} when it is an
 * integer a binary64 holds exactly. The capabilities of this host only take integers, so the
 * canonical form of any other number is not implemented and writing one fails.
 */
public final class Json {
    /** The largest integer a binary64 holds exactly, with all below it. */
    public static final long MAX_INTEGER = (1L << 53) - 1;

    private static final int MAX_DEPTH = 64;

    private final String text;
    private int at;

    private Json(String text) {
        this.text = text;
    }

    /** Reads one document. A member that comes twice in an object is refused. */
    public static Object parse(String text) {
        Json json = new Json(text);
        json.space();
        Object value = json.value(1);
        json.space();
        if (json.at != text.length()) {
            throw json.bad("text after the document");
        }
        return value;
    }

    /** Writes the canonical form. */
    public static String write(Object value) {
        StringBuilder out = new StringBuilder();
        write(value, out);
        return out.toString();
    }

    private IllegalArgumentException bad(String what) {
        return new IllegalArgumentException(what + " at " + at);
    }

    private void space() {
        while (at < text.length() && " \t\r\n".indexOf(text.charAt(at)) >= 0) {
            at++;
        }
    }

    private char next() {
        if (at >= text.length()) {
            throw bad("the document ends early");
        }
        return text.charAt(at++);
    }

    private boolean take(char expected) {
        if (at < text.length() && text.charAt(at) == expected) {
            at++;
            return true;
        }
        return false;
    }

    private Object value(int depth) {
        if (at >= text.length()) {
            throw bad("the document ends early");
        }
        switch (text.charAt(at)) {
            case '{':
                return object(depth);
            case '[':
                return array(depth);
            case '"':
                return string();
            case 't':
                return word("true", Boolean.TRUE);
            case 'f':
                return word("false", Boolean.FALSE);
            case 'n':
                return word("null", null);
            default:
                return number();
        }
    }

    private Object word(String word, Object value) {
        if (!text.startsWith(word, at)) {
            throw bad("an unknown word");
        }
        at += word.length();
        return value;
    }

    private Map<String, Object> object(int depth) {
        if (depth > MAX_DEPTH) {
            throw bad("too many levels");
        }
        // The natural order of a string is the order of its UTF-16 code units, as RFC 8785 asks.
        Map<String, Object> members = new TreeMap<>();
        at++;
        space();
        if (take('}')) {
            return members;
        }
        do {
            space();
            String name = string();
            space();
            if (!take(':')) {
                throw bad("no colon");
            }
            space();
            if (members.containsKey(name)) {
                throw bad("a repeated member");
            }
            members.put(name, value(depth + 1));
            space();
        } while (take(','));
        if (!take('}')) {
            throw bad("an open object");
        }
        return members;
    }

    private List<Object> array(int depth) {
        if (depth > MAX_DEPTH) {
            throw bad("too many levels");
        }
        List<Object> items = new ArrayList<>();
        at++;
        space();
        if (take(']')) {
            return items;
        }
        do {
            space();
            items.add(value(depth + 1));
            space();
        } while (take(','));
        if (!take(']')) {
            throw bad("an open array");
        }
        return items;
    }

    private String string() {
        if (!take('"')) {
            throw bad("no string");
        }
        StringBuilder out = new StringBuilder();
        while (true) {
            char c = next();
            if (c == '"') {
                break;
            }
            if (c < 0x20) {
                throw bad("a control character");
            }
            out.append(c == '\\' ? escape() : c);
        }
        String value = out.toString();
        if (hasLoneSurrogate(value)) {
            throw bad("a lone surrogate");
        }
        return value;
    }

    private char escape() {
        char c = next();
        switch (c) {
            case '"':
            case '\\':
            case '/':
                return c;
            case 'b':
                return '\b';
            case 'f':
                return '\f';
            case 'n':
                return '\n';
            case 'r':
                return '\r';
            case 't':
                return '\t';
            case 'u':
                int unit = 0;
                for (int digit = 0; digit < 4; digit++) {
                    char hex = next();
                    int value = hex < 0x80 ? Character.digit(hex, 16) : -1;
                    if (value < 0) {
                        throw bad("a bad escape");
                    }
                    unit = unit * 16 + value;
                }
                return (char) unit;
            default:
                throw bad("a bad escape");
        }
    }

    static boolean hasLoneSurrogate(String value) {
        for (int index = 0; index < value.length(); index++) {
            char c = value.charAt(index);
            if (Character.isHighSurrogate(c) && index + 1 < value.length()
                    && Character.isLowSurrogate(value.charAt(index + 1))) {
                index++;
            } else if (Character.isSurrogate(c)) {
                return true;
            }
        }
        return false;
    }

    private int digits() {
        int start = at;
        while (at < text.length() && text.charAt(at) >= '0' && text.charAt(at) <= '9') {
            at++;
        }
        if (at == start) {
            throw bad("no digit");
        }
        return at - start;
    }

    private Object number() {
        int start = at;
        take('-');
        boolean zero = at < text.length() && text.charAt(at) == '0';
        if (digits() > 1 && zero) {
            throw bad("a leading zero");
        }
        if (take('.')) {
            digits();
        }
        if (take('e') || take('E')) {
            if (!take('+')) {
                take('-');
            }
            digits();
        }
        String literal = text.substring(start, at);
        double value = Double.parseDouble(literal);
        boolean nonZero = literal.split("[eE]")[0].chars().anyMatch(c -> c >= '1' && c <= '9');
        if (Double.isInfinite(value) || (value == 0 && nonZero)) {
            throw bad("a number out of range");
        }
        if (value == Math.rint(value) && Math.abs(value) <= MAX_INTEGER) {
            return (long) value;
        }
        return value;
    }

    private static void write(Object value, StringBuilder out) {
        if (value instanceof Map<?, ?> members) {
            char separator = '{';
            for (Map.Entry<?, ?> member : new TreeMap<>(members).entrySet()) {
                out.append(separator);
                write((String) member.getKey(), out);
                out.append(':');
                write(member.getValue(), out);
                separator = ',';
            }
            out.append(separator == '{' ? "{}" : "}");
        } else if (value instanceof List<?> items) {
            char separator = '[';
            for (Object item : items) {
                out.append(separator);
                write(item, out);
                separator = ',';
            }
            out.append(separator == '[' ? "[]" : "]");
        } else if (value instanceof String string) {
            write(string, out);
        } else if (value == null || value instanceof Boolean || value instanceof Integer) {
            out.append(value);
        } else if (value instanceof Long number && Math.abs(number) <= MAX_INTEGER) {
            out.append(number.longValue());
        } else {
            throw new IllegalArgumentException("a value without a canonical form here");
        }
    }

    private static void write(String value, StringBuilder out) {
        out.append('"');
        for (int index = 0; index < value.length(); index++) {
            char c = value.charAt(index);
            int known = "\"\\\b\f\n\r\t".indexOf(c);
            if (known >= 0) {
                out.append('\\').append("\"\\bfnrt".charAt(known));
            } else if (c < 0x20) {
                out.append("\\u00").append(Character.forDigit(c >> 4, 16))
                        .append(Character.forDigit(c & 15, 16));
            } else {
                out.append(c);
            }
        }
        out.append('"');
    }
}
