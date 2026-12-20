package io.github.robotou.ssh;

import android.content.Context;
import android.content.SharedPreferences;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;
import org.json.JSONArray;
import org.json.JSONObject;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.util.Arrays;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Device-local, opt-in SSH credentials. Keystore work runs on the SSH worker. */
final class CredentialStore {
    private static final String ALIAS = "robotou.credentials.v1";
    private final SharedPreferences entries;

    CredentialStore(Context context) {
        entries = context.getSharedPreferences("credentials", Context.MODE_PRIVATE);
    }

    static String binding(JSONObject host,String profile,boolean device) {
        String target=new JSONArray().put(profile).put(host.optString("host")).put(host.optInt("port"))
                .put(host.optString("user")).put(device || host.optBoolean("key")).toString();
        return device ? "device."+target : target;
    }

    boolean has(String id) { return entries.contains(id) || usesDeviceKey(id); }
    boolean hasDeviceKey(String id) { return entries.contains("device."+id); }
    boolean usesDeviceKey(String id) { return entries.contains("active."+id) && hasDeviceKey(id); }
    String fingerprint(String id) { return entries.getString("active."+id,""); }

    // Persist before sending the public key so an interrupted install can reuse it.
    synchronized boolean stageDeviceKey(String id,long version,String sealed) {
        if(revision(id)!=version || hasDeviceKey(id))return false;
        return entries.edit().putString("device."+id,sealed).commit();
    }

    synchronized boolean selectDeviceKey(String id,long version,String fingerprint) {
        if(revision(id)!=version || !hasDeviceKey(id))return false;
        entries.edit().putString("active."+id,fingerprint).putLong("rev."+id,version+1).apply();
        return true;
    }
    long revision(String id) { return entries.getLong("rev."+id,0); }

    synchronized void remove(String id) {
        entries.edit().remove(id).remove("device."+id).remove("active."+id).putLong("rev."+id,revision(id)+1).apply();
    }

    // Called on the UI thread after a successful connection. A pending login
    // cannot restore a credential that the user has since removed or replaced.
    synchronized boolean publish(String id, long revision, String sealed) {
        if (revision(id)!=revision) return false;
        entries.edit().putString(id,sealed).putLong("rev."+id,revision+1).apply();
        return true;
    }

    private static synchronized SecretKey master(boolean create) throws Exception {
        KeyStore ks=KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        SecretKey key=(SecretKey)ks.getKey(ALIAS,null);
        if(key!=null)return key;
        if(!create)throw new GeneralSecurityException();
        KeyGenerator gen=KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES,"AndroidKeyStore");
        gen.init(new KeyGenParameterSpec.Builder(ALIAS,KeyProperties.PURPOSE_ENCRYPT|KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256).setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build());
        return gen.generateKey();
    }

    static String seal(String binding,byte[] secret,byte[] privateKey) throws Exception {
        Cipher cipher=Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE,master(true));
        cipher.updateAAD(binding.getBytes(StandardCharsets.UTF_8));
        byte[] iv=cipher.getIV();
        if(iv.length!=12 || secret.length>65536)throw new GeneralSecurityException();
        ByteBuffer data=ByteBuffer.allocate(4+secret.length+(privateKey==null?0:privateKey.length));
        try{
            data.putInt(secret.length).put(secret);
            if(privateKey!=null)data.put(privateKey);
            byte[] payload=cipher.doFinal(data.array());
            return Base64.encodeToString(ByteBuffer.allocate(12+payload.length).put(iv).put(payload).array(),Base64.NO_WRAP);
        }finally{Arrays.fill(data.array(),(byte)0);}
    }

    byte[][] read(String id,String binding,boolean useKey) throws Exception {
        byte[] encrypted=Base64.decode(entries.getString(id,""),Base64.NO_WRAP);
        if(encrypted.length<32 || encrypted.length>131104)throw new GeneralSecurityException();
        Cipher cipher=Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE,master(false),new GCMParameterSpec(128,encrypted,0,12));
        cipher.updateAAD(binding.getBytes(StandardCharsets.UTF_8));
        byte[] clear=cipher.doFinal(encrypted,12,encrypted.length-12);
        try{
            int n=ByteBuffer.wrap(clear).getInt();
            if(n<0 || n>clear.length-4 || useKey!=(clear.length>4+n))throw new GeneralSecurityException();
            return new byte[][]{Arrays.copyOfRange(clear,4,4+n),
                    useKey?Arrays.copyOfRange(clear,4+n,clear.length):null};
        }finally{Arrays.fill(clear,(byte)0);}
    }
}
