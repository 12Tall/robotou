package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.content.Context;
import android.text.InputType;
import android.text.method.PasswordTransformationMethod;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

/** Password mode by default. Some Android keyboards only compose CJK in text mode. */
@android.annotation.SuppressLint("ViewConstructor") // Programmatic dialog with a required hint.
final class PasswordInput extends LinearLayout {
    final EditText field;
    PasswordInput(Context context,int hint){
        super(context);
        setOrientation(VERTICAL);
        field=new EditText(context);
        field.setHint(hint);
        field.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        field.setSaveEnabled(false);
        configure(false);
        addView(field);
        CheckBox compose=new CheckBox(context);
        compose.setText(R.string.password_ime);
        compose.setOnCheckedChangeListener((v,on)->{
            configure(on);
            field.requestFocus();
            context.getSystemService(InputMethodManager.class).restartInput(field);
        });
        addView(compose);
    }
    private void configure(boolean compose){
        field.setSingleLine();
        field.setInputType(InputType.TYPE_CLASS_TEXT |
                (compose?InputType.TYPE_TEXT_VARIATION_NORMAL:InputType.TYPE_TEXT_VARIATION_PASSWORD));
        field.setTransformationMethod(PasswordTransformationMethod.getInstance());
        field.setImeOptions(EditorInfo.IME_ACTION_DONE|EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
                |EditorInfo.IME_FLAG_NO_EXTRACT_UI|EditorInfo.IME_FLAG_NO_FULLSCREEN);
        field.setSelection(field.length());
    }
    byte[] take(){
        ByteBuffer encoded=StandardCharsets.UTF_8.encode(CharBuffer.wrap(field.getText()));
        byte[] bytes=new byte[encoded.remaining()];
        encoded.get(bytes);
        if(encoded.hasArray())Arrays.fill(encoded.array(),(byte)0);
        field.getText().clear();
        return bytes;
    }
    void show(AlertDialog dialog){
        dialog.getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        dialog.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE);
        dialog.setOnDismissListener(d->field.getText().clear());
        field.requestFocus();
        dialog.show();
    }
}
