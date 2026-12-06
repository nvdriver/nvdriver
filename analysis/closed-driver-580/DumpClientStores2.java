// Focused follow-up: (1) every instruction referencing [..+0x2f8] or a
// memory-destination +0x160; (2) the callers of the class-0x25 registrar
// _nv059142rm (the THERM unit client constructor is the caller); (3) the
// candidate constructor/hook functions.
import ghidra.app.script.GhidraScript;
import ghidra.app.decompiler.*;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.*;
import ghidra.program.model.symbol.*;
import java.nio.file.*;
import java.util.*;

public class DumpClientStores2 extends GhidraScript {
    private String dec(Function f) {
        DecompInterface i = new DecompInterface();
        i.toggleCCode(true);
        i.toggleSyntaxTree(true);
        i.openProgram(currentProgram);
        DecompileResults r = i.decompileFunction(f, 180, monitor);
        i.dispose();
        return r != null && r.decompileCompleted() ? r.getDecompiledFunction().getC() : "fail\n";
    }
    private String fn(Address a) {
        Function f = currentProgram.getFunctionManager().getFunctionContaining(a);
        return f == null ? "?" : f.getName() + "@" + f.getEntryPoint();
    }
    @Override
    public void run() throws Exception {
        StringBuilder sb = new StringBuilder();
        InstructionIterator it = currentProgram.getListing().getInstructions(true);
        int s2 = 0, s1 = 0;
        while (it.hasNext()) {
            Instruction ins = it.next();
            String t = ins.toString();
            boolean m2 = t.contains("0x2f8") && t.contains("[");
            boolean m1 = t.contains("0x160") && t.contains("[");
            if (!m2 && !m1) continue;
            int b = t.indexOf('['), c = t.indexOf(',');
            boolean store = b >= 0 && (c < 0 || b < c);
            if (m2) {
                sb.append("2f8 store=").append(store).append(" ").append(ins.getAddress())
                  .append(" ").append(t).append(" fn=").append(fn(ins.getAddress())).append("\n");
                s2++;
            }
            if (m1 && store) {
                sb.append("160 store ").append(ins.getAddress()).append(" ").append(t)
                  .append(" fn=").append(fn(ins.getAddress())).append("\n");
                s1++;
            }
        }
        Symbol sym = null;
        for (Symbol s : currentProgram.getSymbolTable().getSymbols("_nv059142rm")) { sym = s; break; }
        sb.append("\nregistrar=").append(sym).append("\n");
        if (sym != null) {
            Set<Address> funcs = new LinkedHashSet<>();
            for (Reference r : currentProgram.getReferenceManager().getReferencesTo(sym.getAddress())) {
                Function f = currentProgram.getFunctionManager().getFunctionContaining(r.getFromAddress());
                sb.append("ref from ").append(r.getFromAddress()).append(" fn=").append(fn(r.getFromAddress())).append("\n");
                if (f != null) funcs.add(f.getEntryPoint());
            }
            for (Address a : funcs) {
                Function f = currentProgram.getFunctionManager().getFunctionAt(a);
                if (f != null) {
                    sb.append("\n===== caller ").append(f.getName()).append(" @ ").append(a).append(" =====\n");
                    sb.append(dec(f));
                }
            }
        }
        for (String n : new String[] { "_nv059175rm", "_nv059439rm", "_nv059442rm" }) {
            Symbol s = null;
            for (Symbol x : currentProgram.getSymbolTable().getSymbols(n)) { s = x; break; }
            if (s == null) { sb.append("\nMISSING ").append(n).append("\n"); continue; }
            Function f = currentProgram.getFunctionManager().getFunctionAt(s.getAddress());
            sb.append("\n===== ").append(n).append(" @ ").append(s.getAddress()).append(" =====\n");
            sb.append(f != null ? dec(f) : "no function\n");
        }
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/client-stores2-dump.txt"), sb.toString().getBytes());
        println("wrote client-stores2-dump.txt: 2f8=" + s2 + " 160 stores=" + s1);
    }
}
