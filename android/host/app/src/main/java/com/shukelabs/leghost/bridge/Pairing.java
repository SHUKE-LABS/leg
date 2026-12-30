package com.shukelabs.leghost.bridge;

/** The loopback port and the secret that the guest gets as a pairing code. */
public record Pairing(int port, byte[] secret) {
    /** A new secret, on a port of the dynamic range. */
    public static Pairing random() {
        byte[] bytes = Digests.random(2);
        int offset = ((bytes[0] & 0xff) << 8 | (bytes[1] & 0xff)) & 0x3fff;
        return new Pairing(49152 + offset, Digests.random(32));
    }

    /** The code the user pastes into the guest. */
    public String code() {
        return "leg1-" + port + "-" + Digests.hex(secret);
    }

    /** Reads a code this app stored. */
    public static Pairing parse(String code) {
        String[] parts = code.split("-");
        byte[] secret = new byte[32];
        if (parts.length != 3 || parts[2].length() != 64) {
            throw new IllegalArgumentException("not a pairing code");
        }
        for (int index = 0; index < secret.length; index++) {
            secret[index] = (byte) Integer.parseInt(parts[2].substring(index * 2, index * 2 + 2), 16);
        }
        return new Pairing(Integer.parseInt(parts[1]), secret);
    }
}
